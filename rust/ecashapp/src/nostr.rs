use nostr_sdk::prelude::{FinalizeEvent, ToBech32};
use std::{
    collections::{BTreeMap, HashSet},
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    anyhow,
    app_error::EcashAppError,
    await_send, balance,
    db::{
        Contact, ContactCursor, ContactKey, ContactKeyPrefix, ContactSyncConfig,
        ContactSyncConfigKey, NostrRelaysKey, NostrRelaysKeyPrefix, NostrWalletConnectKeyPrefix,
        NostrWalletConnectV2Config, NostrWalletConnectV2Key, NostrWalletConnectV2KeyPrefix,
        NwcLimits, NwcLimitsKey, NwcSpendWindow, NwcSpendWindowKey, Timestamp,
    },
    error_to_flutter, federations, get_event_bus, info_to_flutter,
    multimint::{
        ContactSyncEventKind, FederationSelector, LightningSendOutcome, MultimintEvent,
        NostrRecoveryPhase, RelayStatusKind,
    },
    payment_preview_with_gateways, send,
};
use anyhow::bail;
use bitcoin::Network;
use fedimint_bip39::{Bip39RootSecretStrategy, Mnemonic};
use fedimint_client::{secret::RootSecretStrategy, Client};
use fedimint_core::{
    config::FederationId,
    db::{Database, IDatabaseTransactionOpsCoreTyped},
    invite_code::InviteCode,
    task::TaskGroup,
    util::{retry, FmtCompact, SafeUrl},
};
use fedimint_derive_secret::ChildId;
use futures_util::StreamExt;
use lightning_invoice::Bolt11Invoice;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{oneshot, RwLock},
    time::Instant,
};

pub const DEFAULT_RELAYS: &[&str] = &[
    "wss://relay.damus.io",
    "wss://nos.lol",
    "wss://relay.snort.social",
    "wss://relay.nostr.band",
    "wss://relay.primal.net",
];

/// Relays we shipped as defaults historically that are now permanently offline.
/// Most of the original default set has been dead for years, so federation
/// announcements (kind 38173) — which are published to currently-active relays
/// like nos.lol and snort.social — never reached us, and Discover stalled
/// waiting on the dead connections until the fetch timed out. We prune these
/// from existing wallets on startup. A relay the user added themselves will
/// never be in this list, so their relays are preserved.
const DEPRECATED_DEFAULT_RELAYS: &[&str] = &[
    "wss://nostr.bitcoiner.social",
    "wss://nostr.zebedee.cloud",
    "wss://relay.plebstr.com",
    "wss://relayer.fiatjaf.com",
    "wss://nostr-01.bolt.observer",
    "wss://nostr-relay.wlvs.space",
    "wss://relay.nostr.info",
    "wss://nostr-pub.wellorder.net",
    "wss://nostr1.tunnelsats.com",
];

/// Public fedimint observer instance. It monitors federations submitted to it
/// directly (many of which never publish a nostr announcement), so we query it
/// to widen Discover beyond what is currently announced on nostr.
const FEDERATION_OBSERVER_URL: &str = "https://observer.fedimint.org";

/// Kind of the federation announcement events Discover consumes from relays.
const FEDERATION_ANNOUNCEMENT_KIND: u16 = 38173;

pub const NWC_SUPPORTED_METHODS: &[&str] = &["get_info", "get_balance", "pay_invoice"];

/// Ceiling on a single wallet-connect payment, in msats (5,000 sats).
///
/// The paired client can spend without any on-screen confirmation — the Android
/// listener runs in a background isolate with no UI — so this caps what a
/// compromised or buggy client can move in one request. Sized for the payments
/// wallet-connect actually carries, zaps and other small automated sends, on the
/// principle that the default should cover ordinary use and nothing more. The
/// user can raise or lower it (see [`NwcLimits`]); this is only what applies
/// until they do.
pub const NWC_DEFAULT_MAX_PAYMENT_MSATS: u64 = 5_000 * 1_000;

/// Ceiling on everything wallet-connect spends in one window, in msats
/// (25,000 sats per day).
///
/// The per-payment cap bounds a single request; this bounds the relationship.
/// Without it a client sitting at the per-payment ceiling can simply ask again,
/// so the two together are what make an automated pairing survivable. Set at a
/// few times the per-payment cap so a normal day of small payments fits while a
/// client that starts draining is stopped within a handful of requests.
pub const NWC_DEFAULT_DAILY_BUDGET_MSATS: u64 = 25_000 * 1_000;

/// How much wallet-connect spending is counted against one budget.
const NWC_BUDGET_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// The user's limits, or the built-in defaults where they have not set any.
///
/// Read per request rather than captured when the listener starts, so lowering
/// a limit takes effect on the next payment instead of after a reconnect. The
/// defaults apply from the very first payment — an unconfigured wallet is
/// bounded, not unbounded.
pub(crate) async fn nwc_limits(db: &Database) -> NwcLimits {
    db.begin_transaction_nc()
        .await
        .get_value(&NwcLimitsKey)
        .await
        .unwrap_or(NwcLimits {
            max_payment_msats: NWC_DEFAULT_MAX_PAYMENT_MSATS,
            daily_budget_msats: NWC_DEFAULT_DAILY_BUDGET_MSATS,
        })
}

/// What the current window has already spent, and when it started.
///
/// A window older than [`NWC_BUDGET_WINDOW`] is reported as a fresh empty one.
/// So is a window that claims to start in the future: that means the clock moved
/// backwards, and refusing to age it would freeze wallet-connect spending until
/// the clock caught up. Both cases return `None` for the start, meaning "the
/// next payment begins the window".
fn window_state(stored: Option<NwcSpendWindow>, now: SystemTime) -> (Option<SystemTime>, u64) {
    match stored {
        Some(window) => match now.duration_since(window.started_at.0) {
            Ok(elapsed) if elapsed < NWC_BUDGET_WINDOW => {
                (Some(window.started_at.0), window.spent_msats)
            }
            _ => (None, 0),
        },
        None => (None, 0),
    }
}

/// Refuse a payment that would take the current window over budget.
async fn check_nwc_budget(
    db: &Database,
    amount_msats: u64,
    budget_msats: u64,
) -> Result<(), NwcError> {
    let stored = db
        .begin_transaction_nc()
        .await
        .get_value(&NwcSpendWindowKey)
        .await;
    let (_, spent) = window_state(stored, SystemTime::now());

    let would_total = spent.saturating_add(amount_msats);
    if would_total > budget_msats {
        return Err(NwcError::new(
            NwcErrorCode::QuotaExceeded,
            format!(
                "NWC pay_invoice: {amount_msats} msat would put this wallet at {would_total} msat \
                 against a {budget_msats} msat daily budget ({spent} msat already spent)"
            ),
        ));
    }
    Ok(())
}

/// Count a completed payment against the current window.
///
/// Recorded only after the payment succeeds, so a failed attempt does not
/// consume budget. The amount is what actually left the wallet, fees included —
/// the check beforehand uses the invoice amount, so a window can finish fees
/// over budget, which simply means the next payment is refused sooner.
async fn record_nwc_spend(db: &Database, amount_msats: u64) {
    let mut dbtx = db.begin_transaction().await;
    let now = SystemTime::now();
    let (started_at, spent) = window_state(dbtx.get_value(&NwcSpendWindowKey).await, now);

    dbtx.insert_entry(
        &NwcSpendWindowKey,
        &NwcSpendWindow {
            started_at: Timestamp(started_at.unwrap_or(now)),
            spent_msats: spent.saturating_add(amount_msats),
        },
    )
    .await;
    dbtx.commit_tx().await;
}

/// Domain suffixes that only resolve on a local network (see
/// [`is_local_or_onion`]).
const LOCAL_RELAY_DOMAIN_SUFFIXES: &[&str] = &[".local", ".lan", ".home.arpa", ".internal"];

/// Refuse a relay URL that would carry Nostr traffic in plaintext over the
/// public internet.
///
/// Events are signed and NWC payloads encrypted, so plaintext does not let
/// anyone forge or read requests. It does let anyone on the network path (a
/// café Wi-Fi, an ISP) see which keys talk and when, and drop or delay
/// traffic, without having to run the relay. `ws://` is still allowed where
/// that path is local or already encrypted: loopback, private, link-local and
/// CGNAT/Tailscale addresses, local-only domain suffixes, and `.onion`. Self-
/// hosted relays on a home network often offer nothing else.
///
/// This only guards against accidentally choosing a plaintext public relay;
/// the user typed the URL, so hostname checks are enough. Relays saved before
/// this check existed are left as they are.
pub(crate) fn check_relay_url(relay: &str) -> anyhow::Result<()> {
    let url = nostr_sdk::prelude::RelayUrl::parse(relay)
        .map_err(|e| anyhow::anyhow!("Invalid relay URL: {e}"))?;
    if url.scheme().is_secure() || is_local_or_onion(&url) {
        return Ok(());
    }
    bail!("Relay must use wss://; plain ws:// is only allowed for local or .onion relays")
}

/// Whether a URL's host is somewhere plaintext never crosses the public
/// internet unencrypted: loopback, private, link-local and CGNAT/Tailscale
/// addresses, local-only domain suffixes, or `.onion`.
fn is_local_or_onion(url: &nostr_sdk::prelude::RelayUrl) -> bool {
    url.is_local_addr()
        || url.is_onion()
        || url.domain().is_some_and(|domain| {
            LOCAL_RELAY_DOMAIN_SUFFIXES
                .iter()
                .any(|suffix| domain.ends_with(suffix))
        })
}

/// [`is_local_or_onion`] for a bare host (as `Url::host_str` gives it, IPv6
/// bracketed), so plain-HTTP rules elsewhere, such as LNURL's, share the
/// relays' definition of local.
pub(crate) fn is_local_or_onion_host(host: &str) -> bool {
    nostr_sdk::prelude::RelayUrl::parse(&format!("ws://{host}"))
        .is_ok_and(|url| is_local_or_onion(&url))
}

/// How long to wait for the wallet-connect relay before giving up on this
/// listener run.
const NWC_RELAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How far a wallet-connect request's `created_at` may be from now and still be
/// acted on. Paired apps give up on a request after about a minute, so anything
/// older has already been abandoned; paying it later — when the listener
/// restarts after the budget reset or funds arrived, or when a relay replays it
/// — would move money nobody is waiting for.
const NWC_REQUEST_MAX_AGE: Duration = Duration::from_secs(120);

/// Why a wallet-connect request was dropped without being acted on.
#[derive(Debug, PartialEq, Eq)]
enum StaleNwcRequest {
    /// The client attached a NIP-40 `expiration` that has passed.
    Expired,
    /// Signed more than [`NWC_REQUEST_MAX_AGE`] ago.
    TooOld,
    /// Signed before this listener started. Each listener starts with an empty
    /// seen-events cache (nostr-sdk dedupes only within one client), so without
    /// this a relay could replay a request the previous listener already
    /// handled or refused, and it would be paid once the budget reset or funds
    /// arrived. Requests sent while the wallet was not listening are dropped
    /// too; their sender has given up or can retry.
    BeforeListenerStarted,
    /// Signed more than [`NWC_REQUEST_MAX_AGE`] in the future. Without this
    /// bound, a request stamped by a client whose clock runs ahead would pass
    /// the age check on every restart until that time arrived, which is the
    /// replay window this check exists to close.
    FromTheFuture,
}

/// Decide whether a request is recent enough to act on. Checked per event,
/// not just through the subscription's `since`: a relay is free to ignore the
/// filter, and a long-running subscription's `since` only grows staler.
fn check_request_freshness(
    event: &nostr_sdk::prelude::Event,
    now: nostr_sdk::prelude::Timestamp,
    listener_started_at: nostr_sdk::prelude::Timestamp,
) -> Result<(), StaleNwcRequest> {
    if event.is_expired_at(now) {
        return Err(StaleNwcRequest::Expired);
    }
    if event.created_at < now - NWC_REQUEST_MAX_AGE {
        return Err(StaleNwcRequest::TooOld);
    }
    if event.created_at < listener_started_at {
        return Err(StaleNwcRequest::BeforeListenerStarted);
    }
    if event.created_at > now + NWC_REQUEST_MAX_AGE {
        return Err(StaleNwcRequest::FromTheFuture);
    }
    Ok(())
}

/// Enforce the single-payment ceiling on an incoming wallet-connect payment.
///
/// Takes the limit rather than reading it so the rule stays a pure function of
/// its inputs, and so the caller decides when the value is read.
fn check_nwc_payment_limit(bolt11: &Bolt11Invoice, max_msats: u64) -> Result<(), NwcError> {
    match bolt11.amount_milli_satoshis() {
        Some(msats) if msats > max_msats => Err(NwcError::new(
            NwcErrorCode::QuotaExceeded,
            format!(
                "NWC pay_invoice: invoice is for {msats} msat, over the \
                 {max_msats} msat limit for wallet-connect payments"
            ),
        )),
        Some(_) => Ok(()),
        // An amountless invoice carries no ceiling of its own — the gateway
        // would settle it for whatever the payee asks — so accepting one would
        // defeat the limit entirely.
        None => Err(NwcError::new(
            NwcErrorCode::Other,
            "NWC pay_invoice: invoice has no amount, which is not supported over wallet connect",
        )),
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum WalletConnectRequest {
    #[serde(rename = "pay_invoice")]
    PayInvoice { invoice: String },

    #[serde(rename = "get_balance")]
    GetBalance {},

    #[serde(rename = "get_info")]
    GetInfo {},
}

impl WalletConnectRequest {
    /// Log-safe label for a request. The `Debug` rendering includes the bolt11
    /// invoice, so it must not be used for logging.
    fn method_name(&self) -> &'static str {
        match self {
            WalletConnectRequest::PayInvoice { .. } => "pay_invoice",
            WalletConnectRequest::GetBalance {} => "get_balance",
            WalletConnectRequest::GetInfo {} => "get_info",
        }
    }
}

/// The NIP-47 error codes this wallet reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum NwcErrorCode {
    /// The method is not one this wallet supports.
    NotImplemented,
    /// The federation balance cannot cover the payment.
    InsufficientBalance,
    /// The payment is over the per-payment limit or the daily budget.
    QuotaExceeded,
    /// The payment was attempted and did not go through.
    PaymentFailed,
    /// Something went wrong on the wallet's side.
    Internal,
    /// The request itself is unusable, e.g. an unparseable invoice.
    Other,
}

/// A request that failed, reported to the paired app so it can show why
/// instead of waiting for a reply that never comes.
#[derive(Debug, Serialize)]
pub struct NwcError {
    pub code: NwcErrorCode,
    pub message: String,
}

impl NwcError {
    fn new(code: NwcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Classifies a failed payment. Bad input is the client's to fix, so it
    /// is told apart from a payment that simply did not go through.
    fn from_payment_error(err: &EcashAppError) -> Self {
        let code = match err {
            EcashAppError::InsufficientBalance { .. } => NwcErrorCode::InsufficientBalance,
            EcashAppError::InvalidInvoice(_) | EcashAppError::ExpiredInvoice => NwcErrorCode::Other,
            EcashAppError::NoRouteFound
            | EcashAppError::GatewayOffline
            | EcashAppError::NoGatewaysAvailable
            | EcashAppError::FederationOffline
            | EcashAppError::PaymentRefunded(_)
            | EcashAppError::Timeout
            | EcashAppError::Other(_) => NwcErrorCode::PaymentFailed,
            // Not produced by a Lightning payment.
            EcashAppError::InvalidEcash(_)
            | EcashAppError::EcashAlreadySpent
            | EcashAppError::InvalidBitcoinAddress(_)
            | EcashAppError::InvalidLightningAddress(_)
            | EcashAppError::LnurlAmountMismatch { .. } => NwcErrorCode::Internal,
        };
        Self::new(code, err.to_string())
    }
}

impl std::fmt::Display for NwcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

/// The NIP-47 error reply: `result_type` names the method that failed and
/// `result` is `null`.
#[derive(Debug, Serialize)]
struct WalletConnectErrorResponse<'a> {
    result_type: &'a str,
    error: &'a NwcError,
    /// Serializes as `null`, which NIP-47 requires alongside an error.
    result: (),
}

/// The error to answer a request with when it does not parse.
///
/// Anything that names a method gets an answer: `NOT_IMPLEMENTED` for a
/// method this wallet lacks, `OTHER` for a supported one with bad params.
/// Content that does not even say which method it is gets none, since the
/// reply would have no `result_type`.
fn unparseable_request_error(decrypted: &str) -> Option<(String, NwcError)> {
    let value: serde_json::Value = serde_json::from_str(decrypted).ok()?;
    let method = value.get("method")?.as_str()?.to_string();
    let error = if NWC_SUPPORTED_METHODS.contains(&method.as_str()) {
        NwcError::new(NwcErrorCode::Other, format!("Invalid params for {method}"))
    } else {
        NwcError::new(
            NwcErrorCode::NotImplemented,
            format!("{method} is not supported by this wallet"),
        )
    };
    Some((method, error))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "result_type", content = "result")]
pub enum WalletConnectResponse {
    #[serde(rename = "get_info")]
    GetInfo {
        network: String,
        methods: Vec<String>,
    },

    #[serde(rename = "get_balance")]
    GetBalance { balance: u64 },

    #[serde(rename = "pay_invoice")]
    PayInvoice { preimage: String },
}

#[derive(Clone)]
pub(crate) struct NostrClient {
    nostr_client: nostr_sdk::prelude::Client,
    public_federations: Arc<RwLock<Vec<PublicFederation>>>,
    task_group: TaskGroup,
    db: Database,
    keys: nostr_sdk::prelude::Keys,
    nwc_listeners: Arc<RwLock<BTreeMap<FederationId, oneshot::Sender<()>>>>,
    /// Whether NWC listens in this process at all.
    ///
    /// On desktop it does. On Android the listener runs in the foreground
    /// service's own isolate instead, so spawning one here too would answer
    /// every request twice.
    is_desktop: bool,
}

impl NostrClient {
    pub async fn new(
        db: Database,
        recover_relays: Vec<String>,
        is_desktop: bool,
    ) -> anyhow::Result<NostrClient> {
        let start = Instant::now();
        let entropy = Client::load_decodable_client_secret::<Vec<u8>>(&db).await?;
        let mnemonic = Mnemonic::from_entropy(&entropy)?;
        let keys = Self::derive_keys(&mnemonic)?;

        let client = Self::client_for(&keys);

        let nostr_client = NostrClient {
            nostr_client: client,
            public_federations: Arc::new(RwLock::new(vec![])),
            task_group: TaskGroup::new(),
            db: db.clone(),
            keys,
            nwc_listeners: Arc::new(RwLock::new(BTreeMap::new())),
            is_desktop,
        };

        let mut background_nostr = nostr_client.clone();
        nostr_client
            .task_group
            .spawn_cancellable("update nostr feds", async move {
                info_to_flutter("Initializing Nostr relays...").await;
                background_nostr.add_relays_from_db(recover_relays).await;

                info_to_flutter("Updating federations from nostr in the background...").await;
                background_nostr.update_federations_from_nostr().await;
            });

        Self::purge_legacy_nwc_configs(&db).await;

        // On desktop, we need to spawn the background listener for NWC
        if is_desktop {
            let mut dbtx = db.begin_transaction_nc().await;
            let federation_configs = dbtx
                .find_by_prefix(&NostrWalletConnectV2KeyPrefix)
                .await
                .collect::<Vec<_>>()
                .await;
            for (key, nwc_config) in federation_configs {
                nostr_client
                    .spawn_listen_for_nwc(&key.federation_id, nwc_config)
                    .await;
            }
        }

        info_to_flutter(format!("Initialized Nostr client in {:?}", start.elapsed())).await;
        Ok(nostr_client)
    }

    /// The wallet's Nostr identity, derived from the seed at 1/0, a path that
    /// does not clash with anything Fedimint uses internally.
    ///
    /// The invite code backup is published under this key, so it must never
    /// change for a given seed.
    fn derive_keys(mnemonic: &Mnemonic) -> anyhow::Result<nostr_sdk::prelude::Keys> {
        let global_root_secret = Bip39RootSecretStrategy::<12>::to_root_secret(mnemonic);
        let nostr_key_secret = global_root_secret
            .child_key(ChildId(1))
            .child_key(ChildId(0));
        let keypair = nostr_key_secret.to_secp_key(fedimint_core::secp256k1::SECP256K1);
        // nostr links a newer secp256k1 than fedimint, so the key crosses as bytes.
        let secret_key =
            nostr_sdk::prelude::SecretKey::from_slice(&keypair.secret_key().secret_bytes())?;
        Ok(nostr_sdk::prelude::Keys::new(secret_key))
    }

    /// A client that answers NIP-42 `AUTH` challenges with `keys`. Signing is
    /// otherwise done per event with [`FinalizeEvent`]; the client itself no
    /// longer holds a signer.
    ///
    /// [`FinalizeEvent`]: nostr_sdk::prelude::FinalizeEvent
    fn client_for(keys: &nostr_sdk::prelude::Keys) -> nostr_sdk::prelude::Client {
        nostr_sdk::prelude::Client::builder()
            .authenticator(nostr_sdk::prelude::SignerAuthenticator::new(keys.clone()))
            .build()
    }

    /// Drop any pre-V2 NWC records. Those stored one keypair used as both the
    /// wallet service *and* the client identity, so the connection URI handed to
    /// the paired app contained this wallet's own secret key — anyone who ever
    /// saw that URI can impersonate the service and decrypt its traffic.
    ///
    /// Deliberately not a migration. The credential is already disclosed and
    /// cannot be revoked while it stays in use, so the user has to pair again.
    ///
    /// The legacy key/value types stay defined in `db.rs` purely so this counts
    /// what it removes; the removal itself is by prefix.
    async fn purge_legacy_nwc_configs(db: &Database) {
        let mut dbtx = db.begin_transaction().await;
        let legacy = dbtx
            .find_by_prefix(&NostrWalletConnectKeyPrefix)
            .await
            .collect::<Vec<_>>()
            .await;
        if legacy.is_empty() {
            return;
        }
        dbtx.remove_by_prefix(&NostrWalletConnectKeyPrefix).await;
        dbtx.commit_tx().await;
        error_to_flutter(format!(
            "Removed {} Nostr Wallet Connect connection(s) that used an insecure shared key. \
             Please reconnect your app to create a new connection.",
            legacy.len()
        ))
        .await;
    }

    async fn add_relays_from_db(&self, mut recover_relays: Vec<String>) {
        info_to_flutter(format!("Recovery relays: {:?}", recover_relays)).await;
        let mut relays = Self::get_or_insert_default_relays(self.db.clone()).await;
        recover_relays.append(&mut relays);

        for relay in &recover_relays {
            get_event_bus()
                .publish(MultimintEvent::NostrRelayStatus(
                    relay.clone(),
                    RelayStatusKind::Connecting,
                ))
                .await;
        }

        for relay in recover_relays {
            match self.nostr_client.add_relay(relay.as_str()).await {
                Ok(added) => {
                    if added {
                        info_to_flutter(format!("Successfully added relay: {relay}")).await;
                        get_event_bus()
                            .publish(MultimintEvent::NostrRelayStatus(
                                relay.clone(),
                                RelayStatusKind::Connected,
                            ))
                            .await;
                    }
                }
                Err(err) => {
                    error_to_flutter(format!(
                        "Could not add relay {}: {}",
                        relay,
                        err.fmt_compact()
                    ))
                    .await;
                    get_event_bus()
                        .publish(MultimintEvent::NostrRelayStatus(
                            relay.clone(),
                            RelayStatusKind::Failed,
                        ))
                        .await;
                }
            }
        }
    }

    pub async fn insert_relay(&self, relay_uri: String) -> anyhow::Result<()> {
        check_relay_url(&relay_uri)?;
        let added = self.nostr_client.add_relay(relay_uri.clone()).await?;
        if !added {
            bail!("Relay already added");
        }

        let Ok(Some(relay)) = self.nostr_client.relay(relay_uri.clone()).await else {
            bail!("Could not get relay");
        };

        relay.connect();
        relay.wait_for_connection(Duration::from_secs(15)).await;

        let status = relay.status();
        match status {
            nostr_sdk::prelude::RelayStatus::Connected => {
                info_to_flutter(format!("Connected to relay {}", relay_uri.clone())).await;

                let mut dbtx = self.db.begin_transaction().await;
                dbtx.insert_entry(
                    &NostrRelaysKey { uri: relay_uri },
                    &Timestamp(SystemTime::now()),
                )
                .await;
                dbtx.commit_tx().await;

                Ok(())
            }
            status => Err(anyhow!("Could not connect to relay: {status:?}")),
        }
    }

    pub async fn remove_relay(&self, relay_uri: String) -> anyhow::Result<()> {
        self.nostr_client.remove_relay(relay_uri.clone()).await?;
        let mut dbtx = self.db.begin_transaction().await;
        dbtx.remove_entry(&NostrRelaysKey { uri: relay_uri }).await;
        dbtx.commit_tx().await;

        Ok(())
    }

    async fn get_or_insert_default_relays(db: Database) -> Vec<String> {
        let mut dbtx = db.begin_transaction().await;
        let mut relays = dbtx
            .find_by_prefix(&NostrRelaysKeyPrefix)
            .await
            .map(|(k, _)| k.uri)
            .collect::<Vec<_>>()
            .await;

        let mut changed = false;

        // Migrate existing wallets off the now-defunct default relays so Discover
        // doesn't stall waiting on dead connections (see DEPRECATED_DEFAULT_RELAYS).
        for relay in DEPRECATED_DEFAULT_RELAYS {
            if let Some(pos) = relays.iter().position(|r| r == relay) {
                dbtx.remove_entry(&NostrRelaysKey {
                    uri: relay.to_string(),
                })
                .await;
                relays.remove(pos);
                changed = true;
            }
        }

        // Ensure every current default relay is present. Covers fresh installs
        // (empty set) and existing wallets that predate a newly-added default,
        // without disturbing relays the user added themselves.
        for relay in DEFAULT_RELAYS {
            if !relays.iter().any(|r| r == relay) {
                dbtx.insert_new_entry(
                    &NostrRelaysKey {
                        uri: relay.to_string(),
                    },
                    &Timestamp(SystemTime::now()),
                )
                .await;
                relays.push(relay.to_string());
                changed = true;
            }
        }

        if changed {
            dbtx.commit_tx().await;
        }

        relays
    }

    async fn broadcast_nwc_info(
        nostr_client: &nostr_sdk::prelude::Client,
        keys: &nostr_sdk::prelude::Keys,
        federation_id: &FederationId,
    ) {
        let supported_methods = NWC_SUPPORTED_METHODS.join(" ");
        let event = match nostr_sdk::prelude::EventBuilder::new(
            nostr_sdk::prelude::Kind::WalletConnectInfo,
            supported_methods,
        )
        .finalize(keys)
        {
            Ok(event) => event,
            Err(e) => {
                info_to_flutter(format!("Error signing WalletConnectInfo event: {e:?}")).await;
                return;
            }
        };
        match nostr_client.send_event(&event).await {
            Ok(output) => {
                let hexid = output.id().to_hex();
                let success = output.success;
                let failed = output.failed;
                info_to_flutter(format!("FederationId: {federation_id} Successfully broadcasted WalletConnectInfo: {hexid} Success: {success:?} Failed: {failed:?}")).await;
            }
            Err(e) => {
                info_to_flutter(format!("Error sending WalletConnectInfo event: {e:?}")).await;
            }
        }
    }

    async fn spawn_listen_for_nwc(
        &self,
        federation_id: &FederationId,
        nwc_config: NostrWalletConnectV2Config,
    ) {
        let mut listeners = self.nwc_listeners.write().await;
        if let Some(listener) = listeners.remove(federation_id) {
            info_to_flutter("Sending shutdown signal to previous listening thread").await;
            let _ = listener.send(());
        }
        let (sender, mut receiver) = oneshot::channel::<()>();
        listeners.insert(*federation_id, sender);
        let federation_id = *federation_id;
        self.task_group.spawn_cancellable("desktop nostr wallet connected", async move {
            tokio::select! {
                _ = &mut receiver => {
                    info_to_flutter(format!("Received shutdown signal for {federation_id}")).await;
                }
                _ = Self::listen_for_nwc(&federation_id, nwc_config) => {
                    info_to_flutter(format!("Stopped listening for NWC for {federation_id}")).await;
                }
            }
        });
    }

    /// Blocking NWC listener - runs until the relay connection is closed or an error occurs.
    /// This function is intended to be called directly from the foreground task.
    ///
    /// Not exposed over the bridge: it takes the raw pairing secrets. Dart
    /// starts the listener through `listen_for_nwc_blocking`, which looks the
    /// config up by federation id so the keys never cross the boundary.
    #[flutter_rust_bridge::frb(ignore)]
    pub async fn listen_for_nwc(
        federation_id: &FederationId,
        nwc_config: NostrWalletConnectV2Config,
    ) {
        // Taken on entry rather than once subscribed, so a request sent while
        // the relay connection is still being set up is still answered.
        // Anything a replay could carry over from before this restart was
        // signed earlier than this.
        let listener_started_at = nostr_sdk::prelude::Timestamp::now();
        let Ok(secret_key) =
            nostr_sdk::prelude::SecretKey::from_slice(&nwc_config.service_secret_key)
        else {
            error_to_flutter("NWC service key is corrupt; not listening").await;
            return;
        };
        let Ok(client_secret_key) =
            nostr_sdk::prelude::SecretKey::from_slice(&nwc_config.client_secret_key)
        else {
            error_to_flutter("NWC client key is corrupt; not listening").await;
            return;
        };
        let keys = nostr_sdk::prelude::Keys::new(secret_key.clone());
        // The one client we paired with. Any other author is rejected outright.
        let authorized_client = nostr_sdk::prelude::Keys::new(client_secret_key).public_key();
        let nostr_client = Self::client_for(&keys);

        let relay = nwc_config.relay.clone();
        if let Err(e) = nostr_client.add_relay(relay.clone()).await {
            info_to_flutter(format!(
                "Could not add NWC relay to NWC client {} {e:?}",
                nwc_config.relay
            ))
            .await;
            return;
        }

        let Ok(Some(relay)) = nostr_client.relay(relay).await else {
            info_to_flutter("Could not get relay").await;
            return;
        };

        let status = relay.status();
        info_to_flutter(format!("Relay connection status: {status:?}")).await;
        relay.connect();
        info_to_flutter("Waiting for connection to relay...").await;
        // Bounded: this used to wait `u64::MAX` seconds, so a dead relay meant
        // NWC silently stopped working with no error, forever. Report instead
        // and let the caller decide — the listener is restarted when the
        // foreground service or the app starts again.
        relay.wait_for_connection(NWC_RELAY_CONNECT_TIMEOUT).await;
        if relay.status() != nostr_sdk::prelude::RelayStatus::Connected {
            error_to_flutter(format!(
                "Could not connect to the Nostr Wallet Connect relay {} within {}s; \
                 wallet connect is not running",
                nwc_config.relay,
                NWC_RELAY_CONNECT_TIMEOUT.as_secs()
            ))
            .await;
            return;
        }
        info_to_flutter("Connected to relay!").await;

        // Scope the subscription to requests *from* the paired client and
        // addressed *to* this wallet service. Without the author bound we would
        // receive (and try to decrypt) every NWC request on the relay, and
        // without the p-tag bound we would receive other wallets' traffic.
        //
        // `since` asks the relay not to send requests the freshness check below
        // would drop anyway; that check is what enforces it.
        let filter = nostr_sdk::prelude::Filter::new()
            .kind(nostr_sdk::prelude::Kind::WalletConnectRequest)
            .author(authorized_client)
            .pubkey(keys.public_key())
            .since(listener_started_at);
        // Taken before subscribing: the stream only carries notifications from
        // the moment it is created, so a request delivered right after the
        // subscription is confirmed must not land before we are listening.
        let mut notifications = nostr_client.notifications();
        let Ok(subscription) = nostr_client.subscribe(filter).await else {
            info_to_flutter("Error subscribing to WalletConnectRequest").await;
            return;
        };
        let subscription_id = subscription.value;

        Self::broadcast_nwc_info(&nostr_client, &keys, federation_id).await;

        info_to_flutter(format!(
            "FederationId: {federation_id} Listening for NWC Requests..."
        ))
        .await;

        // Main event loop - runs until the notification stream is closed
        // (which happens when the foreground service is stopped)
        while let Some(notification) = notifications.next().await {
            let nostr_sdk::prelude::ClientNotification::Event { event, .. } = notification else {
                continue;
            };

            if event.kind == nostr_sdk::prelude::Kind::WalletConnectRequest {
                let sender_pubkey = event.pubkey;
                // A relay is free to ignore our filter, so re-check the author
                // here. This is the authorization boundary: everything past it
                // can move money.
                if sender_pubkey != authorized_client {
                    info_to_flutter("Dropping NWC request from an unauthorized sender".to_string())
                        .await;
                    continue;
                }
                // Dropped without a reply: the client stopped waiting long ago,
                // and answering every replayed event would let a relay make us
                // publish on demand.
                if let Err(reason) = check_request_freshness(
                    &event,
                    nostr_sdk::prelude::Timestamp::now(),
                    listener_started_at,
                ) {
                    info_to_flutter(format!(
                        "Dropping stale NWC request {}: {reason:?}",
                        event.id
                    ))
                    .await;
                    continue;
                }
                let Ok(decrypted) =
                    nostr_sdk::prelude::nip04::decrypt(&secret_key, &sender_pubkey, &event.content)
                else {
                    continue;
                };

                let Ok(request) = serde_json::from_str::<WalletConnectRequest>(&decrypted) else {
                    info_to_flutter("Error deserializing WalletConnectRequest").await;
                    if let Some((method, error)) = unparseable_request_error(&decrypted) {
                        Self::broadcast_error(
                            &method,
                            &error,
                            &nostr_client,
                            &keys,
                            &sender_pubkey,
                            event.id,
                        )
                        .await;
                    }
                    continue;
                };

                // Method name only. The `PayInvoice` payload is a full bolt11
                // invoice (amount, payment hash, description), which does not
                // belong in a persistent log.
                let method = request.method_name();
                info_to_flutter(format!("WalletConnectRequest: {method}")).await;
                match Self::handle_request(federation_id, request).await {
                    Ok(response) => {
                        if let Err(err) = Self::broadcast_response(
                            &response,
                            &nostr_client,
                            &keys,
                            &sender_pubkey,
                            event.id,
                        )
                        .await
                        {
                            info_to_flutter(format!(
                                "Error broadcasting WalletConnectResponse: {err:?}"
                            ))
                            .await;
                        }
                    }
                    Err(error) => {
                        info_to_flutter(format!("Error handling WalletConnectRequest: {error}"))
                            .await;
                        Self::broadcast_error(
                            method,
                            &error,
                            &nostr_client,
                            &keys,
                            &sender_pubkey,
                            event.id,
                        )
                        .await;
                    }
                }
            } else {
                info_to_flutter(format!(
                    "Event was not a WalletConnectRequest, continuing... {}",
                    event.kind
                ))
                .await;
            }
        }

        info_to_flutter(format!("Notification stream closed for {federation_id}")).await;

        // Best effort: the client is dropped right after, which closes the
        // connection and the subscription with it.
        if let Err(e) = nostr_client.unsubscribe(&subscription_id).await {
            info_to_flutter(format!("Could not unsubscribe from NWC requests: {e:?}")).await;
        }

        info_to_flutter(format!("FederationId: {federation_id} NWC Done listening")).await;
    }

    /// Answers a request with a NIP-47 error. Failing to send is only logged:
    /// the paired app then falls back to its own timeout, as before errors
    /// were reported at all.
    async fn broadcast_error(
        method: &str,
        error: &NwcError,
        nostr_client: &nostr_sdk::prelude::Client,
        keys: &nostr_sdk::prelude::Keys,
        sender_pubkey: &nostr_sdk::prelude::PublicKey,
        request_event_id: nostr_sdk::prelude::EventId,
    ) {
        let response = WalletConnectErrorResponse {
            result_type: method,
            error,
            result: (),
        };
        if let Err(err) = Self::broadcast_response(
            &response,
            nostr_client,
            keys,
            sender_pubkey,
            request_event_id,
        )
        .await
        {
            info_to_flutter(format!(
                "Error broadcasting WalletConnect error reply: {err:?}"
            ))
            .await;
        }
    }

    async fn broadcast_response(
        response: &(impl Serialize + Sync),
        nostr_client: &nostr_sdk::prelude::Client,
        keys: &nostr_sdk::prelude::Keys,
        sender_pubkey: &nostr_sdk::prelude::PublicKey,
        request_event_id: nostr_sdk::prelude::EventId,
    ) -> anyhow::Result<()> {
        // Signed once, so every retry resends the same event rather than a
        // fresh one with a new id and timestamp.
        let event = Self::response_event(response, keys, sender_pubkey, request_event_id)?;

        retry(
            "broadcast wallet response",
            fedimint_core::util::backoff_util::background_backoff(),
            || async {
                match nostr_client.send_event(&event).await {
                    Ok(output) => {
                        info_to_flutter(format!("Broadcasted WalletConnectResponse: {output:?}"))
                            .await;
                        if output.failed.is_empty() && !output.success.is_empty() {
                            return Ok(());
                        }
                    }
                    Err(e) => {
                        info_to_flutter(format!(
                            "Error broadcasting WalletConnect response: {e:?}"
                        ))
                        .await;
                    }
                }

                Err(anyhow!("Error broadcasting WalletConnect response"))
            },
        )
        .await?;
        Ok(())
    }

    /// Builds the signed NIP-47 reply to `request_event_id`.
    ///
    /// The `p` tag names the paired client (`sender_pubkey`), not this wallet:
    /// clients find their replies by filtering on it, so tagging our own key
    /// left them timing out on requests the wallet had already carried out.
    fn response_event(
        response: &(impl Serialize + Sync),
        keys: &nostr_sdk::prelude::Keys,
        sender_pubkey: &nostr_sdk::prelude::PublicKey,
        request_event_id: nostr_sdk::prelude::EventId,
    ) -> anyhow::Result<nostr_sdk::prelude::Event> {
        let content = serde_json::to_string(response)?;
        let encrypted_content =
            nostr_sdk::prelude::nip04::encrypt(keys.secret_key(), sender_pubkey, content)?;
        Ok(nostr_sdk::prelude::EventBuilder::new(
            nostr_sdk::prelude::Kind::WalletConnectResponse,
            encrypted_content,
        )
        .tag(nostr_sdk::prelude::Tag::public_key(*sender_pubkey))
        .tag(nostr_sdk::prelude::Tag::event(request_event_id))
        .finalize(keys)?)
    }

    /// Works out the reply to an authorized request. Errors are returned
    /// rather than logged so the caller can report them to the paired app.
    async fn handle_request(
        federation_id: &FederationId,
        request: WalletConnectRequest,
    ) -> Result<WalletConnectResponse, NwcError> {
        match request {
            WalletConnectRequest::GetInfo {} => {
                let network = federations()
                    .await
                    .into_iter()
                    .find(|(selector, _)| selector.federation_id == *federation_id)
                    .and_then(|(selector, _)| selector.network)
                    .ok_or_else(|| {
                        NwcError::new(
                            NwcErrorCode::Internal,
                            "The federation for this connection is not available",
                        )
                    })?;
                let methods = NWC_SUPPORTED_METHODS
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>();
                Ok(WalletConnectResponse::GetInfo { network, methods })
            }
            WalletConnectRequest::GetBalance {} => {
                let balance = balance(federation_id)
                    .await
                    .map_err(|e| NwcError::new(NwcErrorCode::Internal, format!("{e:#}")))?;
                Ok(WalletConnectResponse::GetBalance { balance })
            }
            WalletConnectRequest::PayInvoice { invoice } => {
                // Bound the request before doing any work for it. Parsing is
                // local, so an oversized or unbounded invoice is rejected
                // without the gateway round trips `payment_preview_with_gateways`
                // would otherwise perform on the caller's behalf.
                let bolt11 = Bolt11Invoice::from_str(&invoice).map_err(|e| {
                    NwcError::new(
                        NwcErrorCode::Other,
                        format!("NWC pay_invoice: could not parse invoice: {e}"),
                    )
                })?;
                let db = crate::get_db();
                let limits = nwc_limits(&db).await;
                check_nwc_payment_limit(&bolt11, limits.max_payment_msats)?;
                // Checked against the invoice amount so an over-budget request is
                // turned away before the gateway round trips below, same as the
                // per-payment cap above.
                check_nwc_budget(
                    &db,
                    bolt11.amount_milli_satoshis().unwrap_or_default(),
                    limits.daily_budget_msats,
                )
                .await?;

                let payment_preview = payment_preview_with_gateways(federation_id, invoice.clone())
                    .await
                    .map_err(|e| NwcError::from_payment_error(&EcashAppError::from(e)))?;
                let preview = payment_preview.gateway_previews.first().ok_or_else(|| {
                    NwcError::from_payment_error(&EcashAppError::NoGatewaysAvailable)
                })?;
                let gateway = &preview.gateway;
                info_to_flutter(format!(
                    "Processing NWC PayInvoice. PaymentPreview Gateway: {} IsLNv2: {}",
                    gateway.endpoint, gateway.is_lnv2
                ))
                .await;
                let operation_id = send(
                    federation_id,
                    invoice,
                    gateway.endpoint.clone(),
                    gateway.is_lnv2,
                    preview.amount_with_fees,
                    preview.federation_fee,
                    preview.gateway_fee,
                    None,
                )
                .await
                .map_err(|e| NwcError::from_payment_error(&e))?;
                match await_send(federation_id, operation_id).await {
                    LightningSendOutcome::Success(preimage) => {
                        record_nwc_spend(&db, preview.amount_with_fees).await;
                        Ok(WalletConnectResponse::PayInvoice { preimage })
                    }
                    LightningSendOutcome::Failure(err) => {
                        info_to_flutter(format!("NWC Payment Failure: {err}")).await;
                        Err(NwcError::from_payment_error(&err))
                    }
                }
            }
        }
    }

    pub async fn get_public_federations(&mut self, force_update: bool) -> Vec<PublicFederation> {
        let update = {
            let public_federations = self.public_federations.read().await;
            public_federations.is_empty() || force_update
        };

        if update {
            self.update_federations_from_nostr().await;
        }

        self.public_federations.read().await.clone()
    }

    async fn update_federations_from_nostr(&mut self) {
        self.nostr_client.connect().await;

        // Deduplicate by federation_id across all sources so the same federation
        // isn't shown twice (e.g. returned by several relays, or by both nostr
        // and the observer).
        let mut deduped: std::collections::HashMap<FederationId, PublicFederation> =
            std::collections::HashMap::new();

        // Source 1: live nostr announcements (kind 38173).
        let filter = nostr_sdk::prelude::Filter::new()
            .kind(nostr_sdk::prelude::Kind::from(FEDERATION_ANNOUNCEMENT_KIND));
        match self
            .nostr_client
            .fetch_events(filter)
            .timeout(Duration::from_secs(1))
            .await
        {
            Ok(events) => {
                let all_events: Vec<_> = events.into_iter().collect();
                info_to_flutter(format!(
                    "Fetched {} federation announcement(s) (kind 38173) from nostr",
                    all_events.len()
                ))
                .await;

                let mut skipped_regtest = 0usize;
                let mut failed = 0usize;
                for event in &all_events {
                    if let Ok(Network::Regtest) = PublicFederation::parse_network(&event.tags) {
                        // Skip over regtest advertisements
                        skipped_regtest += 1;
                        continue;
                    }

                    match PublicFederation::try_from(event.clone()) {
                        Ok(pub_fed) => {
                            deduped.insert(pub_fed.federation_id, pub_fed);
                        }
                        Err(e) => {
                            // Log why an announcement was dropped so we can spot
                            // announcements with missing/unexpected tags.
                            failed += 1;
                            error_to_flutter(format!(
                                "Skipping federation announcement {}: {e:#}",
                                event.id
                            ))
                            .await;
                        }
                    }
                }

                info_to_flutter(format!(
                    "Discover: {} unique federation(s) from {} nostr announcement(s) \
                     ({} regtest skipped, {} failed to parse)",
                    deduped.len(),
                    all_events.len(),
                    skipped_regtest,
                    failed
                ))
                .await;
            }
            Err(e) => {
                error_to_flutter(format!("Failed to fetch events from nostr: {e}")).await;
            }
        }

        // Source 2: federations tracked by the fedimint observer. Live nostr
        // entries carry richer metadata (network/about/picture), so they win on
        // overlap; the observer only fills in federations nostr discovery missed.
        let before = deduped.len();
        for fed in self.fetch_observer_federations().await {
            deduped.entry(fed.federation_id).or_insert(fed);
        }
        info_to_flutter(format!(
            "Discover: added {} federation(s) from the fedimint observer ({} total)",
            deduped.len().saturating_sub(before),
            deduped.len()
        ))
        .await;

        let mut public_federations = self.public_federations.write().await;
        *public_federations = deduped.into_values().collect();
    }

    /// Fetches the federations tracked by the fedimint observer
    /// (`FEDERATION_OBSERVER_URL`). These are submitted to the observer directly
    /// for monitoring and may never have published a nostr announcement, so they
    /// surface federations live nostr discovery misses. Returns an empty list
    /// (and logs) on any failure so Discover degrades to nostr-only rather than
    /// breaking.
    async fn fetch_observer_federations(&self) -> Vec<PublicFederation> {
        #[derive(Deserialize)]
        struct ObserverFederation {
            id: String,
            name: Option<String>,
            invite: String,
        }

        let url = format!("{FEDERATION_OBSERVER_URL}/api/federations");
        let response = match crate::net::http_client()
            .get(&url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                error_to_flutter(format!("Failed to reach fedimint observer: {e}")).await;
                return Vec::new();
            }
        };

        let federations: Vec<ObserverFederation> = match response.json().await {
            Ok(federations) => federations,
            Err(e) => {
                error_to_flutter(format!("Failed to parse fedimint observer response: {e}")).await;
                return Vec::new();
            }
        };

        federations
            .into_iter()
            .filter_map(|fed| {
                // Skip unnamed entries (poor Discover UX) and anything we can't
                // actually identify or join.
                let federation_name = fed.name?;
                let federation_id = FederationId::from_str(&fed.id).ok()?;
                InviteCode::from_str(&fed.invite).ok()?;
                Some(PublicFederation {
                    federation_name,
                    federation_id,
                    invite_codes: vec![fed.invite],
                    about: None,
                    picture: None,
                    modules: Vec::new(),
                    // The observer is a mainnet federation tracker and doesn't
                    // report the network. Default to mainnet; any signet/test
                    // federation that is also on nostr keeps its real network
                    // because the live nostr entry wins the merge above.
                    network: Network::Bitcoin.to_string(),
                })
            })
            .collect()
    }

    pub async fn get_backup_invite_codes(&self) -> Vec<String> {
        let pubkey = self.keys.public_key();
        info_to_flutter(format!("Getting backup invite codes for {}", pubkey)).await;

        get_event_bus()
            .publish(MultimintEvent::NostrRecoveryPhase(
                NostrRecoveryPhase::ConnectingToRelays,
            ))
            .await;
        self.nostr_client.connect().await;

        get_event_bus()
            .publish(MultimintEvent::NostrRecoveryPhase(
                NostrRecoveryPhase::FetchingBackup,
            ))
            .await;

        let filter = nostr_sdk::prelude::Filter::new()
            .author(pubkey)
            .kind(nostr_sdk::prelude::Kind::from(30000))
            .custom_tag(
                nostr_sdk::prelude::SingleLetterTag::LOWERCASE_D,
                "fedimint-backup",
            );
        let mut invite_codes: Vec<String> = Vec::new();
        match self
            .nostr_client
            .fetch_events(filter)
            .timeout(Duration::from_secs(60))
            .await
        {
            Ok(events) => {
                get_event_bus()
                    .publish(MultimintEvent::NostrRecoveryPhase(
                        NostrRecoveryPhase::DecryptingInvites,
                    ))
                    .await;
                let all_events: Vec<_> = events.into_iter().collect();
                for event in all_events {
                    if let Ok(decrypted) = nostr_sdk::prelude::nip04::decrypt(
                        self.keys.secret_key(),
                        &pubkey,
                        event.content,
                    ) {
                        let codes = decrypted.split(",");
                        for code in codes {
                            if InviteCode::from_str(code).is_ok() {
                                invite_codes.push(code.to_string());
                            }
                        }
                    }
                }
            }
            Err(e) => {
                error_to_flutter(format!(
                    "Failed to fetch replaceable events from nostr: {e}"
                ))
                .await;
            }
        }

        invite_codes
    }

    pub async fn get_nwc_connection_info(&self) -> Vec<(FederationSelector, NWCConnectionInfo)> {
        let feds = federations().await;
        let mut dbtx = self.db.begin_transaction().await;
        let federation_configs = dbtx
            .find_by_prefix(&NostrWalletConnectV2KeyPrefix)
            .await
            .collect::<Vec<_>>()
            .await;
        federation_configs
            .iter()
            .filter_map(|(key, config)| {
                let info = Self::connection_info(config)?;
                // A config can outlive the federation it points at (left while
                // the NWC entry stayed); skip it rather than panicking.
                let selector = feds
                    .iter()
                    .find(|fed| fed.0.federation_id == key.federation_id)?
                    .0
                    .clone();
                Some((selector, info))
            })
            .collect::<Vec<_>>()
    }

    /// Public half of the pairing: the service key identifies the wallet, the
    /// client secret is what the paired app authenticates with. Both are
    /// rendered the same way here and at pairing time so the connection URI is
    /// stable across restarts.
    fn connection_info(config: &NostrWalletConnectV2Config) -> Option<NWCConnectionInfo> {
        let service_secret =
            nostr_sdk::prelude::SecretKey::from_slice(&config.service_secret_key).ok()?;
        let client_secret =
            nostr_sdk::prelude::SecretKey::from_slice(&config.client_secret_key).ok()?;
        let service_keys = nostr_sdk::prelude::Keys::new(service_secret);
        Some(NWCConnectionInfo {
            public_key: service_keys.public_key().to_hex(),
            relay: config.relay.clone(),
            secret: client_secret.to_secret_hex(),
        })
    }

    pub async fn set_nwc_connection_info(
        &mut self,
        federation_id: FederationId,
        relay: String,
        is_desktop: bool,
    ) -> NWCConnectionInfo {
        let mut dbtx = self.db.begin_transaction().await;
        // Two separate identities: the service key stays here, the client key
        // is what we hand out. Reusing one keypair for both would put this
        // wallet's own secret in the connection URI.
        let service_keys = nostr_sdk::prelude::Keys::generate();
        let client_keys = nostr_sdk::prelude::Keys::generate();
        let nwc_config = NostrWalletConnectV2Config {
            service_secret_key: service_keys
                .secret_key()
                .as_secret_bytes()
                .try_into()
                .expect("Could not serialize service secret key"),
            client_secret_key: client_keys
                .secret_key()
                .as_secret_bytes()
                .try_into()
                .expect("Could not serialize client secret key"),
            relay: relay.clone(),
        };
        dbtx.insert_entry(&NostrWalletConnectV2Key { federation_id }, &nwc_config)
            .await;

        dbtx.commit_tx().await;

        let public_key = service_keys.public_key().to_hex();
        if is_desktop {
            self.spawn_listen_for_nwc(&federation_id, nwc_config).await;
        }
        NWCConnectionInfo {
            public_key,
            relay,
            secret: client_keys.secret_key().to_secret_hex(),
        }
    }

    pub async fn remove_nwc_connection_info(&self, federation_id: FederationId) {
        // Remove from database
        let mut dbtx = self.db.begin_transaction().await;
        dbtx.remove_entry(&NostrWalletConnectV2Key { federation_id })
            .await;
        dbtx.commit_tx().await;

        self.stop_nwc_listener(&federation_id).await;
    }

    /// Stops the in-process NWC listener for a federation, leaving its stored
    /// pairing alone.
    ///
    /// This is what leaving a federation needs. The pairing row is deliberately
    /// kept so that re-joining picks it back up with the credentials the user
    /// already handed out, but the listener itself has to go: it holds a live
    /// relay subscription and would keep fielding `pay_invoice` requests for a
    /// wallet that is no longer there.
    ///
    /// Only covers the desktop listener. On Android the listener runs in the
    /// foreground-service isolate, with its own Rust instance and its own copy
    /// of this map, so Dart stops that one when the federation is left.
    pub(crate) async fn stop_nwc_listener(&self, federation_id: &FederationId) {
        let mut listeners = self.nwc_listeners.write().await;
        if let Some(sender) = listeners.remove(federation_id) {
            info_to_flutter(format!("Stopping NWC listener for {federation_id}")).await;
            let _ = sender.send(());
        }
    }

    /// Restarts the NWC listener for a federation that has just been joined,
    /// if it still has a pairing from before.
    ///
    /// The counterpart to [`Self::stop_nwc_listener`]. Leaving a federation
    /// stops its listener but deliberately keeps the pairing row, so joining
    /// again has to put the listener back — otherwise the NWC screen would show
    /// a live pairing that nothing is actually answering until the next app
    /// launch, which is the one place that used to spawn these.
    ///
    /// A no-op on Android, where the listener belongs to the foreground service
    /// isolate rather than to this process.
    pub(crate) async fn restart_nwc_listener(&self, federation_id: &FederationId) {
        if !self.is_desktop {
            return;
        }

        let mut dbtx = self.db.begin_transaction_nc().await;
        let Some(nwc_config) = dbtx
            .get_value(&NostrWalletConnectV2Key {
                federation_id: *federation_id,
            })
            .await
        else {
            return;
        };

        info_to_flutter(format!(
            "Restarting NWC listener for re-joined federation {federation_id}"
        ))
        .await;
        self.spawn_listen_for_nwc(federation_id, nwc_config).await;
    }

    /// Get NWC config for a federation and return it.
    /// This is used by the blocking listen function.
    ///
    /// Not exposed over the bridge: the config holds both pairing secrets.
    #[flutter_rust_bridge::frb(ignore)]
    pub async fn get_nwc_config(
        &self,
        federation_id: FederationId,
    ) -> anyhow::Result<(NostrWalletConnectV2Config, NWCConnectionInfo)> {
        let mut dbtx = self.db.begin_transaction().await;

        let existing_config = dbtx
            .get_value(&NostrWalletConnectV2Key { federation_id })
            .await
            .ok_or(anyhow!("NostrWalletConnectV2Key does not exist"))?;

        let info = Self::connection_info(&existing_config)
            .ok_or(anyhow!("Stored NWC keys are corrupt"))?;
        Ok((existing_config, info))
    }

    pub async fn get_relays(&self) -> Vec<(String, bool)> {
        let relays = Self::get_or_insert_default_relays(self.db.clone()).await;
        let mut relays_and_status = Vec::new();
        for uri in relays {
            if let Ok(Some(relay)) = self.nostr_client.relay(uri.clone()).await {
                relays_and_status.push((
                    uri,
                    relay.status() == nostr_sdk::prelude::RelayStatus::Connected,
                ));
            } else {
                relays_and_status.push((uri, false));
            }
        }

        relays_and_status
    }

    pub async fn backup_invite_codes(&self, invite_codes: Vec<String>) -> anyhow::Result<()> {
        self.nostr_client.connect().await;

        let pubkey = self.keys.public_key();
        let serialized_invite_codes = invite_codes.join(",");
        let encrypted_content = nostr_sdk::prelude::nip04::encrypt(
            self.keys.secret_key(),
            &pubkey,
            serialized_invite_codes,
        )?;

        // Signed once, so every retry resends the same event rather than a
        // fresh one with a new id and timestamp.
        let event = nostr_sdk::prelude::EventBuilder::new(
            nostr_sdk::prelude::Kind::from(30000),
            encrypted_content,
        )
        .tag(nostr_sdk::prelude::Tag::public_key(pubkey))
        .tag(nostr_sdk::prelude::Tag::identifier("fedimint-backup"))
        .finalize(&self.keys)?;

        retry(
            "broadcast fedimint backoff",
            fedimint_core::util::backoff_util::background_backoff(),
            || async {
                match self.nostr_client.send_event(&event).await {
                    Ok(output) => {
                        // `send_event` returns `Ok` when the *call*
                        // completed, including when every relay rejected the
                        // event. Treating that as success short-circuits the
                        // retry wrapped around this closure, so a transient
                        // all-relay failure — offline, rate limited, defaults
                        // unreachable — got exactly one attempt and was dropped.
                        //
                        // This backup is best effort by design: relays may prune
                        // whenever they like and the seed phrase is the real
                        // backup. Best effort still means noticing that nothing
                        // was accepted and trying again, rather than not looking.
                        if !output.success.is_empty() {
                            info_to_flutter(format!(
                                "Broadcasted Fedimint backup to {} relay(s), {} rejected",
                                output.success.len(),
                                output.failed.len()
                            ))
                            .await;
                            return Ok(());
                        }
                        error_to_flutter(format!(
                            "No relay accepted the Fedimint backup ({} rejected); retrying",
                            output.failed.len()
                        ))
                        .await;
                    }
                    Err(e) => {
                        info_to_flutter(format!("Error broadcasting Fedimint backup: {e:?}")).await;
                    }
                }

                Err(anyhow!("Error broadcasting Fedimint backup"))
            },
        )
        .await?;

        Ok(())
    }

    /// Fetch follows list for any pubkey (Kind 3 contact list)
    pub async fn get_follows_for_pubkey(&self, npub: String) -> anyhow::Result<Vec<String>> {
        self.nostr_client.connect().await;

        let pubkey = nostr_sdk::prelude::PublicKey::parse(&npub)?;
        let filter = nostr_sdk::prelude::Filter::new()
            .author(pubkey)
            .kind(nostr_sdk::prelude::Kind::ContactList)
            .limit(1);

        let events = self
            .nostr_client
            .fetch_events(filter)
            .timeout(Duration::from_secs(10))
            .await?;

        let events_vec: Vec<_> = events.into_iter().collect();
        if events_vec.is_empty() {
            return Ok(Vec::new());
        }

        // Get the most recent event
        let contact_list = events_vec
            .into_iter()
            .max_by_key(|e| e.created_at)
            .ok_or_else(|| anyhow!("No contact list found"))?;

        // Extract p tags (followed pubkeys)
        let follows: Vec<String> = contact_list
            .tags
            .public_keys()
            .map(|public_key| public_key.to_bech32().expect("Could not encode to bech32"))
            .collect();

        info_to_flutter(format!("Found {} follows for {}", follows.len(), npub)).await;
        Ok(follows)
    }

    /// Fetch Nostr profiles (Kind 0) for a list of npubs
    pub async fn fetch_nostr_profiles(
        &self,
        npubs: Vec<String>,
    ) -> anyhow::Result<Vec<NostrProfile>> {
        if npubs.is_empty() {
            return Ok(Vec::new());
        }

        self.nostr_client.connect().await;

        // Convert npubs to public keys
        let pubkeys: Vec<nostr_sdk::prelude::PublicKey> = npubs
            .iter()
            .filter_map(|npub| nostr_sdk::prelude::PublicKey::parse(npub).ok())
            .collect();

        if pubkeys.is_empty() {
            return Ok(Vec::new());
        }

        // Chunk requests to avoid timeouts with large batches
        const CHUNK_SIZE: usize = 100;
        let mut all_profiles: BTreeMap<nostr_sdk::prelude::PublicKey, nostr_sdk::prelude::Event> =
            BTreeMap::new();

        for chunk in pubkeys.chunks(CHUNK_SIZE) {
            let filter = nostr_sdk::prelude::Filter::new()
                .authors(chunk.to_vec())
                .kind(nostr_sdk::prelude::Kind::Metadata);

            let events = self
                .nostr_client
                .fetch_events(filter)
                .timeout(Duration::from_secs(15))
                .await?;

            // Group by author and take the most recent profile for each
            for event in events {
                all_profiles
                    .entry(event.pubkey)
                    .and_modify(|existing| {
                        if event.created_at > existing.created_at {
                            *existing = event.clone();
                        }
                    })
                    .or_insert(event);
            }

            // Emit progress event with count of profiles with lightning addresses
            let synced_count = all_profiles
                .values()
                .filter_map(|event| NostrProfile::try_from(event.clone()).ok())
                .filter(|profile| profile.lud16.as_ref().is_some_and(|l| !l.is_empty()))
                .count();

            get_event_bus()
                .publish(MultimintEvent::ContactSync(
                    ContactSyncEventKind::Progress {
                        synced: synced_count,
                    },
                ))
                .await;
        }

        let profiles: Vec<NostrProfile> = all_profiles
            .into_values()
            .filter_map(|event| NostrProfile::try_from(event).ok())
            .collect();

        info_to_flutter(format!("Fetched {} profiles", profiles.len())).await;
        Ok(profiles)
    }

    /// Resolve and verify a NIP-05 identifier, returning the npub if valid
    pub async fn verify_nip05(&self, nip05_id: &str) -> anyhow::Result<String> {
        // Parse the NIP-05 identifier (user@domain.com or _@domain.com)
        let parts: Vec<&str> = nip05_id.split('@').collect();
        if parts.len() != 2 {
            bail!("Invalid NIP-05 identifier format");
        }

        let name = parts[0];
        let domain = parts[1];

        // Build the URL for the well-known file
        let url = format!("https://{}/.well-known/nostr.json?name={}", domain, name);

        // Make the HTTP request
        let client = crate::net::http_client_builder()
            .timeout(Duration::from_secs(10))
            .build()?;

        let response = client.get(&url).send().await?;

        if !response.status().is_success() {
            bail!("NIP-05 verification failed: HTTP {}", response.status());
        }

        let json: serde_json::Value = response.json().await?;

        // Extract the public key from the response
        let pubkey_hex = json
            .get("names")
            .and_then(|names| names.get(name))
            .and_then(|pk| pk.as_str())
            .ok_or_else(|| anyhow!("Name not found in NIP-05 response"))?;

        // Convert hex public key to npub
        let pubkey = nostr_sdk::prelude::PublicKey::from_hex(pubkey_hex)?;
        Ok(pubkey.to_bech32().expect("Could not encode to bech32"))
    }

    // === Contact Database Operations ===

    /// Check if contacts have been imported (by checking if any contacts exist)
    pub async fn has_imported_contacts(&self) -> bool {
        let mut dbtx = self.db.begin_transaction_nc().await;
        let contacts: Vec<_> = dbtx
            .find_by_prefix(&ContactKeyPrefix)
            .await
            .collect::<Vec<_>>()
            .await;
        !contacts.is_empty()
    }

    /// Get contact sync configuration
    pub async fn get_contact_sync_config(&self) -> Option<ContactSyncConfig> {
        let mut dbtx = self.db.begin_transaction_nc().await;
        dbtx.get_value(&ContactSyncConfigKey).await
    }

    /// Set up contact sync with an npub
    pub async fn set_contact_sync_config(&self, npub: String, enabled: bool) {
        let config = ContactSyncConfig {
            npub,
            last_sync_at: None,
            sync_enabled: enabled,
        };
        let mut dbtx = self.db.begin_transaction().await;
        dbtx.insert_entry(&ContactSyncConfigKey, &config).await;
        dbtx.commit_tx().await;
    }

    /// Clear all contacts and stop syncing
    pub async fn clear_contacts_and_stop_sync(&self) -> usize {
        let mut dbtx = self.db.begin_transaction().await;

        // Get all contacts to count them
        let contacts: Vec<_> = dbtx.find_by_prefix(&ContactKeyPrefix).await.collect().await;
        let count = contacts.len();

        dbtx.remove_by_prefix(&ContactKeyPrefix).await;

        // Remove sync config (this stops syncing)
        dbtx.remove_entry(&ContactSyncConfigKey).await;

        dbtx.commit_tx().await;

        info_to_flutter(format!("Cleared {} contacts and stopped syncing", count)).await;
        count
    }

    /// Sync contacts from Nostr follows
    /// Fetches follows from the configured npub, filters to those with lightning addresses,
    /// and updates the contact database
    pub async fn sync_contacts(&self) {
        let Some(config) = self.get_contact_sync_config().await else {
            return;
        };

        if !config.sync_enabled {
            return;
        }

        // Publish sync started event
        get_event_bus()
            .publish(MultimintEvent::ContactSync(ContactSyncEventKind::Started))
            .await;

        // Fetch follows for the configured npub
        let follows = match self.get_follows_for_pubkey(config.npub.clone()).await {
            Ok(f) => f,
            Err(e) => {
                let error_msg = format!("Failed to fetch follows: {}", e);
                error_to_flutter(error_msg).await;
                get_event_bus()
                    .publish(MultimintEvent::ContactSync(ContactSyncEventKind::Error(
                        "Failed to fetch follows".to_string(),
                    )))
                    .await;
                return;
            }
        };

        if follows.is_empty() {
            // Update last sync time even if no follows
            let updated_config = ContactSyncConfig {
                npub: config.npub,
                last_sync_at: Some(Self::now_millis()),
                sync_enabled: true,
            };
            let mut dbtx = self.db.begin_transaction().await;
            dbtx.insert_entry(&ContactSyncConfigKey, &updated_config)
                .await;
            dbtx.commit_tx().await;

            get_event_bus()
                .publish(MultimintEvent::ContactSync(
                    ContactSyncEventKind::Completed {
                        added: 0,
                        updated: 0,
                        removed: 0,
                    },
                ))
                .await;
            return;
        }

        // Fetch profiles for follows
        let profiles = match self.fetch_nostr_profiles(follows).await {
            Ok(p) => p,
            Err(e) => {
                let error_msg = format!("Failed to fetch profiles: {}", e);
                error_to_flutter(error_msg).await;
                get_event_bus()
                    .publish(MultimintEvent::ContactSync(ContactSyncEventKind::Error(
                        "Failed to fetch profiles".to_string(),
                    )))
                    .await;
                return;
            }
        };

        // Filter to only profiles with lightning addresses
        let profiles_with_ln: Vec<NostrProfile> = profiles
            .into_iter()
            .filter(|p| p.lud16.as_ref().is_some_and(|l| !l.is_empty()))
            .collect();

        // Get current contacts
        let current_contacts = self
            .get_all_contacts()
            .await
            .into_iter()
            .map(|c| (c.npub.clone(), c))
            .collect::<BTreeMap<String, _>>();
        let new_npubs: HashSet<String> = profiles_with_ln.iter().map(|p| p.npub.clone()).collect();

        // Determine adds, updates, removes
        let to_add: Vec<&NostrProfile> = profiles_with_ln
            .iter()
            .filter(|p| !current_contacts.contains_key(&p.npub))
            .collect();
        let to_remove: Vec<&Contact> = current_contacts
            .values()
            .filter(|p| !new_npubs.contains(&p.npub))
            .collect();
        let to_update: Vec<&NostrProfile> = profiles_with_ln
            .iter()
            .filter(|p| current_contacts.contains_key(&p.npub))
            .collect();

        let now = Self::now_millis();
        let mut dbtx = self.db.begin_transaction().await;

        // Remove contacts that are no longer follows
        for contact in &to_remove {
            dbtx.remove_entry(&ContactKey {
                npub: contact.npub.clone(),
            })
            .await;
        }

        // Add new contacts
        for profile in &to_add {
            let contact = Contact {
                npub: profile.npub.clone(),
                name: profile.name.clone(),
                display_name: profile.display_name.clone(),
                picture: profile.picture.clone(),
                lud16: profile.lud16.clone(),
                nip05: profile.nip05.clone(),
                nip05_verified: false,
                about: profile.about.clone(),
                created_at: now,
                last_paid_at: None,
            };
            dbtx.insert_entry(
                &ContactKey {
                    npub: profile.npub.clone(),
                },
                &contact,
            )
            .await;
        }

        // Update existing contacts (preserve last_paid_at and created_at)
        for profile in &to_update {
            if let Some(existing) = current_contacts.get(&profile.npub) {
                let contact = Contact {
                    npub: profile.npub.clone(),
                    name: profile.name.clone(),
                    display_name: profile.display_name.clone(),
                    picture: profile.picture.clone(),
                    lud16: profile.lud16.clone(),
                    nip05: profile.nip05.clone(),
                    nip05_verified: existing.nip05_verified,
                    about: profile.about.clone(),
                    created_at: existing.created_at,
                    last_paid_at: existing.last_paid_at,
                };
                dbtx.insert_entry(
                    &ContactKey {
                        npub: profile.npub.clone(),
                    },
                    &contact,
                )
                .await;
            }
        }

        // Update sync timestamp
        let updated_config = ContactSyncConfig {
            npub: config.npub,
            last_sync_at: Some(now),
            sync_enabled: true,
        };
        dbtx.insert_entry(&ContactSyncConfigKey, &updated_config)
            .await;

        dbtx.commit_tx().await;

        let result = (to_add.len(), to_update.len(), to_remove.len());

        info_to_flutter(format!(
            "Contact sync: +{} added, ~{} updated, -{} removed",
            result.0, result.1, result.2
        ))
        .await;

        // Publish sync completed event
        get_event_bus()
            .publish(MultimintEvent::ContactSync(
                ContactSyncEventKind::Completed {
                    added: result.0,
                    updated: result.1,
                    removed: result.2,
                },
            ))
            .await;
    }

    /// Helper to get current time as milliseconds since Unix epoch
    fn now_millis() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Get all contacts, sorted by last_paid_at (most recent first), then by created_at
    pub async fn get_all_contacts(&self) -> Vec<Contact> {
        let mut dbtx = self.db.begin_transaction_nc().await;
        let mut contacts: Vec<Contact> = dbtx
            .find_by_prefix(&ContactKeyPrefix)
            .await
            .map(|(_, contact)| contact)
            .collect()
            .await;

        // Sort by last_paid_at descending (recent first), then created_at descending
        contacts.sort_by(|a, b| match (&b.last_paid_at, &a.last_paid_at) {
            (Some(b_time), Some(a_time)) => b_time.cmp(a_time),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.created_at.cmp(&a.created_at),
        });

        contacts
    }

    /// Get paginated contacts with cursor-based pagination
    pub async fn paginate_contacts(
        &self,
        cursor: Option<ContactCursor>,
        limit: usize,
    ) -> Vec<Contact> {
        let mut dbtx = self.db.begin_transaction_nc().await;
        let mut contacts: Vec<Contact> = dbtx
            .find_by_prefix(&ContactKeyPrefix)
            .await
            .map(|(_, contact)| contact)
            .collect()
            .await;

        // Sort by last_paid_at descending (recent first), then created_at descending
        contacts.sort_by(|a, b| match (&b.last_paid_at, &a.last_paid_at) {
            (Some(b_time), Some(a_time)) => b_time.cmp(a_time),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.created_at.cmp(&a.created_at),
        });

        // Apply cursor filtering
        let mut result = Vec::new();
        let mut skip_until_cursor = cursor.is_some();

        for contact in contacts {
            if skip_until_cursor {
                if let Some(ref cur) = cursor {
                    // Check if this is the cursor contact
                    if contact.npub == cur.npub {
                        skip_until_cursor = false;
                    }
                }
                continue;
            }

            result.push(contact);
            if result.len() >= limit {
                break;
            }
        }

        result
    }

    /// Get a single contact by npub
    pub async fn get_contact(&self, npub: &str) -> Option<Contact> {
        let mut dbtx = self.db.begin_transaction_nc().await;
        dbtx.get_value(&ContactKey {
            npub: npub.to_string(),
        })
        .await
    }

    /// Search contacts with pagination
    pub async fn paginate_search_contacts(
        &self,
        query: &str,
        cursor: Option<ContactCursor>,
        limit: usize,
    ) -> Vec<Contact> {
        let query_lower = query.to_lowercase();
        let all_contacts = self.get_all_contacts().await;

        // Filter contacts based on query
        let mut filtered: Vec<Contact> = all_contacts
            .into_iter()
            .filter(|contact| {
                contact.npub.to_lowercase().contains(&query_lower)
                    || contact
                        .name
                        .as_ref()
                        .map(|n| n.to_lowercase().contains(&query_lower))
                        .unwrap_or(false)
                    || contact
                        .display_name
                        .as_ref()
                        .map(|d| d.to_lowercase().contains(&query_lower))
                        .unwrap_or(false)
                    || contact
                        .nip05
                        .as_ref()
                        .map(|n| n.to_lowercase().contains(&query_lower))
                        .unwrap_or(false)
                    || contact
                        .lud16
                        .as_ref()
                        .map(|l| l.to_lowercase().contains(&query_lower))
                        .unwrap_or(false)
            })
            .collect();

        // Sort by last_paid_at descending, then created_at descending (same as get_all_contacts)
        filtered.sort_by(|a, b| match (&b.last_paid_at, &a.last_paid_at) {
            (Some(b_time), Some(a_time)) => b_time.cmp(a_time),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.created_at.cmp(&a.created_at),
        });

        // Apply cursor filtering
        let mut result = Vec::new();
        let mut skip_until_cursor = cursor.is_some();

        for contact in filtered {
            if skip_until_cursor {
                if let Some(ref cur) = cursor {
                    if contact.npub == cur.npub {
                        skip_until_cursor = false;
                    }
                }
                continue;
            }

            result.push(contact);
            if result.len() >= limit {
                break;
            }
        }

        result
    }
}

#[derive(Debug, Clone)]
pub struct NWCConnectionInfo {
    pub public_key: String,
    pub relay: String,
    pub secret: String,
}

#[derive(Clone, Eq, PartialEq, Serialize, Debug)]
pub struct PublicFederation {
    pub federation_name: String,
    pub federation_id: FederationId,
    pub invite_codes: Vec<String>,
    pub about: Option<String>,
    pub picture: Option<String>,
    pub modules: Vec<String>,
    pub network: String,
}

impl TryFrom<nostr_sdk::prelude::Event> for PublicFederation {
    type Error = anyhow::Error;

    fn try_from(event: nostr_sdk::prelude::Event) -> Result<Self, Self::Error> {
        // A relay is free to return more than the subscription filter asked
        // for, so re-check the kind rather than trusting the filter to have
        // kept non-announcements out.
        if event.kind != nostr_sdk::prelude::Kind::from(FEDERATION_ANNOUNCEMENT_KIND) {
            anyhow::bail!("Event is not a federation announcement");
        }

        let tags = event.tags;

        // Required fields. A well-formed announcement must identify the
        // federation (`d`), provide an invite code (`u`) so the user can join,
        // name itself (content), and declare its network (`n`). We intentionally
        // drop announcements missing any of these: a federation with no network
        // tag also has no name to show, which is a poor Discover experience.
        let federation_id = Self::parse_federation_id(&tags)?;
        let invite_codes = Self::parse_invite_codes(&tags, &federation_id)?;
        let (federation_name, about, picture) = Self::parse_content(event.content)?;
        let network = Self::parse_network(&tags)?;

        // `modules` is a non-standard custom tag that most announcers omit, so it
        // stays best-effort — requiring it would hide otherwise-valid federations.
        let modules = Self::parse_modules(&tags).unwrap_or_default();

        Ok(PublicFederation {
            federation_name,
            federation_id,
            invite_codes,
            about,
            picture,
            modules,
            network: network.to_string(),
        })
    }
}

impl PublicFederation {
    fn parse_network(tags: &nostr_sdk::prelude::Tags) -> anyhow::Result<Network> {
        let n_tag = tags
            .iter()
            .find(|tag| tag.kind() == "n")
            .ok_or(anyhow::anyhow!("n_tag not present"))?;
        let network = n_tag
            .content()
            .ok_or(anyhow::anyhow!("n_tag has no content"))?;
        match network {
            "mainnet" => Ok(Network::Bitcoin),
            network_str => {
                let network = Network::from_str(network_str)?;
                Ok(network)
            }
        }
    }

    fn parse_content(content: String) -> anyhow::Result<(String, Option<String>, Option<String>)> {
        match serde_json::from_str::<serde_json::Value>(&content) {
            Ok(json @ serde_json::Value::Object(_)) => {
                let federation_name = Self::parse_federation_name(&json)?;
                let about = json
                    .get("about")
                    .and_then(|val| val.as_str())
                    .map(|val| val.to_string());

                let picture = Self::parse_picture(&json);
                Ok((federation_name, about, picture))
            }
            // Not a JSON object: either not JSON at all, or a scalar such as
            // `2024`, `null` or `"Quoted Fed"`. Interpret the entire content as
            // the federation name.
            _ => Ok((content, None, None)),
        }
    }

    fn parse_federation_name(json: &serde_json::Value) -> anyhow::Result<String> {
        // First try to parse using the "name" key
        let federation_name = json.get("name");
        match federation_name {
            Some(name) => Ok(name
                .as_str()
                .ok_or(anyhow!("name is not a string"))?
                .to_string()),
            None => {
                // Try to parse using "federation_name" key
                let federation_name = json
                    .get("federation_name")
                    .ok_or(anyhow!("Could not get federation name"))?;
                Ok(federation_name
                    .as_str()
                    .ok_or(anyhow!("federation name is not a string"))?
                    .to_string())
            }
        }
    }

    fn parse_picture(json: &serde_json::Value) -> Option<String> {
        let picture = json.get("picture");
        if let Some(picture) = picture {
            if let Some(pic_url) = picture.as_str() {
                // Verify that the picture is a URL
                let safe_url = SafeUrl::parse(pic_url).ok()?;
                return Some(safe_url.without_auth().ok()?.as_str().to_string());
            }
        }

        None
    }

    fn parse_federation_id(tags: &nostr_sdk::prelude::Tags) -> anyhow::Result<FederationId> {
        let d_tag = tags.identifier().ok_or(anyhow!("d_tag is not present"))?;
        let federation_id = FederationId::from_str(&d_tag)?;
        Ok(federation_id)
    }

    /// Reads the invite code from the `u` tag and checks that it actually points
    /// at `federation_id`, the federation the announcement claims to be (`d` tag).
    ///
    /// Discover previews the invite under the announcement's own name, so an
    /// invite for a different federation would let an announcement borrow a
    /// trusted federation's id and name while sending the user somewhere else.
    fn parse_invite_codes(
        tags: &nostr_sdk::prelude::Tags,
        federation_id: &FederationId,
    ) -> anyhow::Result<Vec<String>> {
        let u_tag = tags
            .iter()
            .find(|tag| tag.kind() == "u")
            .ok_or(anyhow!("u_tag does not exist"))?;
        let invite = u_tag.content().ok_or(anyhow!("No content for u_tag"))?;
        let invite_code = InviteCode::from_str(invite)?;
        if invite_code.federation_id() != *federation_id {
            bail!(
                "u_tag invite code is for federation {}, but d_tag announces {}",
                invite_code.federation_id(),
                federation_id
            );
        }
        Ok(vec![invite.to_string()])
    }

    fn parse_modules(tags: &nostr_sdk::prelude::Tags) -> anyhow::Result<Vec<String>> {
        let modules = tags
            .iter()
            .find(|tag| tag.kind() == "modules")
            .ok_or(anyhow!("No modules tag"))?
            .content()
            .ok_or(anyhow!("modules should have content"))?
            .split(",")
            .map(|m| m.to_string())
            .collect::<Vec<_>>();
        Ok(modules)
    }
}

/// Nostr profile data parsed from Kind 0 events
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NostrProfile {
    pub npub: String,
    pub name: Option<String>,
    pub display_name: Option<String>,
    pub picture: Option<String>,
    pub lud16: Option<String>,
    pub nip05: Option<String>,
    pub about: Option<String>,
}

impl TryFrom<nostr_sdk::prelude::Event> for NostrProfile {
    type Error = anyhow::Error;

    fn try_from(event: nostr_sdk::prelude::Event) -> Result<Self, Self::Error> {
        if event.kind != nostr_sdk::prelude::Kind::Metadata {
            bail!("Event is not a metadata event");
        }

        let npub = event
            .pubkey
            .to_bech32()
            .expect("Could not encode to bech32");
        let json: serde_json::Value = serde_json::from_str(&event.content)?;

        Ok(NostrProfile {
            npub,
            name: json.get("name").and_then(|v| v.as_str()).map(String::from),
            display_name: json
                .get("display_name")
                .and_then(|v| v.as_str())
                .map(String::from),
            picture: json
                .get("picture")
                .and_then(|v| v.as_str())
                .map(String::from),
            lud16: json.get("lud16").and_then(|v| v.as_str()).map(String::from),
            nip05: json.get("nip05").and_then(|v| v.as_str()).map(String::from),
            about: json.get("about").and_then(|v| v.as_str()).map(String::from),
        })
    }
}

#[cfg(test)]
mod tests;
