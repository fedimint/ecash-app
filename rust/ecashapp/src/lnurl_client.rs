//! LNURL support: LUD-01/06/16 (resolving a Lightning Address or bech32 LNURL
//! to a payable invoice) and LUD-03/17 (the withdraw flow behind Boltcards).
//!
//! `lnurl-rs` still owns bech32 and Lightning Address parsing, the tag dispatch,
//! and the typed response bodies. What lives here is what it gives us no hook
//! for: the HTTP fetch itself — so it goes through [`crate::net::http_client`]
//! and inherits its timeout — and the LUD-06 error envelope.
//!
//! The `#[frb]` entry points that call in here stay in `lib.rs`, which is where
//! the Flutter-facing surface lives.

use std::str::FromStr;
use std::sync::OnceLock;

use anyhow::{anyhow, bail};
use flutter_rust_bridge::frb;
use lightning_invoice::Bolt11Invoice;

use crate::app_error::EcashAppError;

/// Longest server-supplied LNURL error reason we will carry in an error message.
///
/// The text is written by whoever runs the endpoint. It only reaches the app log
/// today, but an unbounded one would still be theirs to write there.
const REASON_MAX_LEN: usize = 160;

/// Pull the `reason` out of a LUD-06 error body: `{"status":"ERROR","reason":...}`.
///
/// Returns `None` for anything else, including an `ERROR` carrying no usable
/// reason.
///
/// The reason is sanitized here because this is the point that knows it is
/// untrusted: control characters are folded to spaces and runs of whitespace
/// collapsed (otherwise a server could forge line breaks in the log), then it is
/// capped at [`REASON_MAX_LEN`].
fn service_reason(json: &serde_json::Value) -> Option<String> {
    let obj = json.as_object()?;
    if !obj.get("status")?.as_str()?.eq_ignore_ascii_case("error") {
        return None;
    }

    let reason = obj
        .get("reason")?
        .as_str()?
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    if reason.is_empty() {
        return None;
    }

    Some(match reason.char_indices().nth(REASON_MAX_LEN) {
        Some((cutoff, _)) => format!("{}\u{2026}", &reason[..cutoff]),
        None => reason,
    })
}

/// GET an LNURL endpoint and return the parsed JSON body, failing with the
/// server's own reason when it answers with a LUD-06 error.
///
/// We do the fetch because `lnurl-rs` gives us no hook for that check:
/// `AsyncClient::make_request` hands the body to `decode_ln_url_response`, which
/// requires a `tag` field, so a spec-compliant `200 {"status":"ERROR",...}` comes
/// back as a bare `InvalidResponse`. Both spellings fail closed, but only one of
/// them says why in the log. Anything that is *not* an error response is handed
/// to `lnurl-rs` unchanged, so its tag dispatch and typed responses still apply.
///
/// The error body is checked before the HTTP status so that servers answering
/// with the reason alongside a 4xx are covered too — `error_for_status()`, which
/// `lnurl-rs` calls first, discards the body in exactly that case.
async fn fetch_json(url: &str) -> Result<serde_json::Value, EcashAppError> {
    check_lnurl_url(url).map_err(EcashAppError::other)?;
    let response = lnurl_http_client().get(url).send().await.map_err(|e| {
        EcashAppError::other(format!(
            "LNURL request failed: {}",
            redact_request_error(url, e)
        ))
    })?;

    let status = response.status();
    let body = response.text().await.map_err(|e| {
        EcashAppError::other(format!(
            "LNURL response could not be read: {}",
            redact_request_error(url, e)
        ))
    })?;

    let json: serde_json::Value = match serde_json::from_str(&body) {
        Ok(json) => json,
        // A non-JSON body on a failing status is just the server's error page;
        // the status is the useful half of that.
        Err(_) if !status.is_success() => {
            return Err(EcashAppError::other(format!(
                "LNURL server returned HTTP {status}"
            )))
        }
        Err(e) => {
            return Err(EcashAppError::other(format!(
                "LNURL response was not JSON: {e}"
            )))
        }
    };

    if let Some(reason) = service_reason(&json) {
        return Err(EcashAppError::other(format!(
            "LNURL server rejected the request: {reason}"
        )));
    }

    if !status.is_success() {
        return Err(EcashAppError::other(format!(
            "LNURL server returned HTTP {status}"
        )));
    }

    Ok(json)
}

/// Resolve a Lightning Address (LUD-16) or a bech32 LNURL (LUD-01) to its
/// LNURL-pay parameters.
///
/// A malformed input is a distinct, user-actionable error. Everything past that
/// point is a reachability/protocol failure, which stays generic so the UI can
/// fall back to its "could not reach" message.
pub(crate) async fn fetch_pay_params(
    lnurl_or_address: &str,
) -> Result<lnurl::pay::PayResponse, EcashAppError> {
    let lnurl = match lnurl::lightning_address::LightningAddress::from_str(lnurl_or_address) {
        Ok(lightning_address) => lightning_address.lnurl(),
        _ => lnurl::lnurl::LnUrl::from_str(lnurl_or_address)
            .map_err(|e| EcashAppError::InvalidLightningAddress(e.to_string()))?,
    };

    let json = fetch_json(&lnurl.url).await?;

    // `lnurl-rs` still owns the tag dispatch and the typed response bodies; we
    // only took over the fetch.
    let response = lnurl::decode_ln_url_response_from_json(json)
        .map_err(|e| EcashAppError::other(format!("LNURL request failed: {e}")))?;

    match response {
        lnurl::LnUrlResponse::LnUrlPayResponse(pay_response) => Ok(pay_response),
        other => Err(EcashAppError::other(format!(
            "Unexpected response from lnurl: {other:?}"
        ))),
    }
}

/// Request an invoice from an LNURL-pay callback (LUD-06).
///
/// Mirrors `lnurl-rs`'s `AsyncClient::get_invoice` — same bounds check, same
/// callback URL construction — but routes the fetch through [`fetch_json`].
/// The callback is where servers report most of what went wrong ("amount below
/// minimum", "recipient is offline"), and it is also where `lnurl-rs` loses the
/// message most completely: it deserializes straight into `LnURLPayInvoice`, so
/// an error body fails on the missing `pr` field instead.
pub(crate) async fn fetch_invoice(
    pay_response: &lnurl::pay::PayResponse,
    amount_msats: u64,
) -> Result<Bolt11Invoice, EcashAppError> {
    if amount_msats < pay_response.min_sendable || amount_msats > pay_response.max_sendable {
        return Err(EcashAppError::other(format!(
            "LNURL server accepts {} to {} msat, but {amount_msats} msat was requested",
            pay_response.min_sendable, pay_response.max_sendable
        )));
    }

    let separator = if pay_response.callback.contains('?') {
        '&'
    } else {
        '?'
    };
    let callback_url = format!("{}{separator}amount={amount_msats}", pay_response.callback);

    let json = fetch_json(&callback_url).await?;
    let invoice: lnurl::pay::LnURLPayInvoice = serde_json::from_value(json)
        .map_err(|e| EcashAppError::other(format!("LNURL invoice fetch failed: {e}")))?;

    Bolt11Invoice::from_str(invoice.invoice())
        .map_err(|e| EcashAppError::InvalidInvoice(e.to_string()))
}

/// LUD-06 requires the wallet to check that the invoice an LNURL-pay server
/// hands back actually matches what was asked for. [`fetch_invoice`]
/// validates the *requested* amount against the server's `min/maxSendable` and
/// then returns the server's invoice verbatim, so nothing upstream of here
/// catches a server that answers a 10 sat request with a 10,000 sat invoice:
/// the fedimint modules fund a contract for the invoice's amount, while the fee
/// quote the user approved was computed on the requested amount.
///
/// `expected_network` is `None` when the federation's network is unknown, in
/// which case the network check is skipped — the amount check is not optional.
pub(crate) fn verify_invoice(
    bolt11: &Bolt11Invoice,
    requested_msats: u64,
    expected_network: Option<bitcoin::Network>,
) -> Result<(), EcashAppError> {
    match bolt11.amount_milli_satoshis() {
        Some(invoice_msats) if invoice_msats == requested_msats => {}
        Some(invoice_msats) => {
            return Err(EcashAppError::LnurlAmountMismatch {
                requested_msats,
                invoice_msats,
            })
        }
        // An amountless invoice would let the gateway settle for any value it
        // likes, so it is never acceptable as an answer to an amount request.
        None => {
            return Err(EcashAppError::InvalidInvoice(
                "LNURL server returned an invoice with no amount".to_string(),
            ))
        }
    }

    if let Some(expected) = expected_network {
        let invoice_network = bolt11.network();
        if invoice_network != expected {
            return Err(EcashAppError::InvalidInvoice(format!(
                "LNURL server returned a {invoice_network} invoice, but this federation is on {expected}"
            )));
        }
    }

    Ok(())
}

/// Does this text look like something LNURL can resolve?
///
/// Used by the scanner to classify pasted or scanned text before committing to a
/// network round trip. `lnurl-rs`'s address parser is strict (RFC-ish, via
/// `email_address`), which is what keeps arbitrary text containing an `@` from
/// being taken for a Lightning Address.
pub(crate) fn is_lnurl_or_address(text: &str) -> bool {
    lnurl::lnurl::LnUrl::from_str(text).is_ok()
        || lnurl::lightning_address::LightningAddress::from_str(text).is_ok()
}

// --- LNURL withdraw (LUD-03 / LUD-17) ---------------------------------------

/// Parameters returned by a LNURLw (LNURL Withdraw) endpoint.
/// Shown to the user before they confirm a Boltcard withdraw.
#[derive(Debug)]
#[frb]
pub struct LnurlWithdrawParams {
    pub callback: String,
    pub k1: String,
    pub min_withdrawable_msats: u64,
    pub max_withdrawable_msats: u64,
    pub default_description: String,
}

/// Fetch withdraw parameters from a LNURLw HTTPS endpoint (LUD-03 / LUD-17).
/// Pure read — no side effects. Call this before showing the user anything to
/// confirm, and well before any money moves.
///
/// Accepts the `http(s)://` URL or a raw `lnurlw://` URI, which
/// [`withdraw_uri_to_http`] converts. Deep links pass the raw URI, so only Rust
/// decides which hosts may use plain HTTP.
pub(crate) async fn fetch_withdraw_params(url: &str) -> anyhow::Result<LnurlWithdrawParams> {
    let converted = withdraw_uri_to_http(url);
    let url = converted.as_deref().unwrap_or(url);
    check_lnurl_url(url).map_err(|e| anyhow!(e))?;
    let resp: serde_json::Value = lnurl_http_client()
        .get(url)
        .send()
        .await
        .map_err(|e| anyhow!("LNURLw request failed: {}", redact_request_error(url, e)))?
        .json()
        .await
        .map_err(|e| {
            anyhow!(
                "LNURLw response could not be read: {}",
                redact_request_error(url, e)
            )
        })?;
    parse_withdraw_response(resp)
}

/// Describe a failed LNURL request without its URL.
///
/// reqwest appends the full request URL to its error text ("... for url
/// (https://...)"). LNURL URLs carry one-time secrets: a Boltcard tap's `p`/`c`,
/// a withdraw's `k1`. These errors reach the persistent log through Dart, and
/// a request that failed may never have reached the server, so a logged
/// secret could still be redeemable. The host alone is enough to tell which
/// service failed.
///
/// The cause chain is kept (`{:#}`): it says *why* the request failed, such as
/// a redirect refused by [`lnurl_http_client`], and none of it carries the URL.
fn redact_request_error(url: &str, e: reqwest::Error) -> String {
    let error = format!("{:#}", anyhow::Error::new(e.without_url()));
    match reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
    {
        Some(host) => format!("{error} (host {host})"),
        None => error,
    }
}

/// Why an LNURL URL may not be fetched, if it may not. The reason never
/// includes the URL, which may carry one-time secrets.
///
/// HTTPS only, except plain HTTP to a local or `.onion` host (the same hosts
/// relays may reach over `ws://`), which regtest and local development use.
/// Anywhere else, anyone on the network path could swap the pay invoice for
/// their own of the same amount, which [`verify_invoice`] cannot detect, or
/// read a withdraw's `k1` and a Boltcard's `p`/`c`. Credentials in the URL are
/// refused too: no LNURL service needs them, and `user@host` is how a URL is
/// made to look like it points somewhere it does not.
fn insecure_lnurl_reason(url: &reqwest::Url) -> Option<&'static str> {
    let allowed = match url.scheme() {
        "https" => true,
        "http" => url
            .host_str()
            .is_some_and(crate::nostr::is_local_or_onion_host),
        _ => false,
    };
    if !allowed {
        return Some("LNURL must use https:// (plain http:// only to a local or .onion host)");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Some("LNURL URL must not contain credentials");
    }
    None
}

/// Refuse `url` unless [`insecure_lnurl_reason`] allows it. Every LNURL request
/// goes through here, however its URL arrived: a bech32 LNURL, a Lightning
/// Address, a server-supplied callback, or `lnurlw://`.
fn check_lnurl_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("Invalid LNURL URL: {e}"))?;
    insecure_lnurl_reason(&parsed).map_or(Ok(()), |reason| Err(reason.to_string()))
}

/// reqwest's own default; the custom policy below has to enforce it itself.
const LNURL_MAX_REDIRECTS: usize = 10;

static LNURL_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// HTTP client for LNURL. reqwest follows redirects by default, including from
/// `https://` to `http://`, so every hop is held to [`insecure_lnurl_reason`]
/// too. Separate from [`crate::net::http_client`] so the policy cannot affect
/// unrelated requests.
fn lnurl_http_client() -> reqwest::Client {
    LNURL_CLIENT
        .get_or_init(|| {
            crate::net::http_client_builder()
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= LNURL_MAX_REDIRECTS {
                        return attempt.error("too many redirects");
                    }
                    match insecure_lnurl_reason(attempt.url()) {
                        Some(reason) => attempt.error(reason),
                        None => attempt.follow(),
                    }
                }))
                .build()
                .expect("Could not build LNURL HTTP client")
        })
        .clone()
}

fn parse_withdraw_response(resp: serde_json::Value) -> anyhow::Result<LnurlWithdrawParams> {
    // LUD-03: the server may return an error before we even get to the withdraw params.
    if resp.get("status").and_then(|s| s.as_str()) == Some("ERROR") {
        let reason = resp
            .get("reason")
            .and_then(|r| r.as_str())
            .unwrap_or("unknown error");
        bail!("LNURLw service error: {reason}");
    }

    let tag = resp.get("tag").and_then(|t| t.as_str()).unwrap_or("");
    if tag != "withdrawRequest" {
        bail!("Expected LNURLw withdraw response (tag=withdrawRequest), got: {tag:?}");
    }

    Ok(LnurlWithdrawParams {
        callback: resp["callback"]
            .as_str()
            .ok_or_else(|| anyhow!("LNURLw response missing callback"))?
            .to_string(),
        k1: resp["k1"]
            .as_str()
            .ok_or_else(|| anyhow!("LNURLw response missing k1"))?
            .to_string(),
        min_withdrawable_msats: resp["minWithdrawable"]
            .as_u64()
            .ok_or_else(|| anyhow!("LNURLw response missing minWithdrawable"))?,
        max_withdrawable_msats: resp["maxWithdrawable"]
            .as_u64()
            .ok_or_else(|| anyhow!("LNURLw response missing maxWithdrawable"))?,
        default_description: resp["defaultDescription"]
            .as_str()
            .unwrap_or("")
            .to_string(),
    })
}

/// LUD-03: hand a freshly minted invoice to the withdraw callback so the service
/// (e.g. a Boltcard) can pay it.
///
/// Returns once the service has accepted the invoice; it settles asynchronously,
/// so the caller still has to await the receive operation.
pub(crate) async fn submit_withdraw_invoice(
    callback: &str,
    k1: &str,
    invoice: &str,
) -> anyhow::Result<()> {
    let callback_url = build_withdraw_callback_url(callback, k1, invoice);
    let resp = fetch_json(&callback_url).await?;
    check_withdraw_callback_response(&resp)
}

/// LUD-03: only an explicit `{"status":"OK"}` means the service took the invoice.
///
/// Anything else — `{}`, a proxy's `{"detail": ...}`, a rate limiter's body — must
/// fail here, or the caller waits out its receive timeout for a payment nobody
/// sent. Errors and non-2xx statuses are already rejected by [`fetch_json`].
fn check_withdraw_callback_response(resp: &serde_json::Value) -> anyhow::Result<()> {
    let status = resp.get("status").and_then(|s| s.as_str());
    if status.is_some_and(|s| s.eq_ignore_ascii_case("ok")) {
        return Ok(());
    }

    // serde_json escapes control characters, so the excerpt cannot forge log lines.
    let body = resp.to_string();
    let excerpt = match body.char_indices().nth(REASON_MAX_LEN) {
        Some((cutoff, _)) => format!("{}\u{2026}", &body[..cutoff]),
        None => body,
    };
    bail!("LNURLw service did not confirm the withdraw: {excerpt}");
}

/// LUD-03: append k1 and pr to the callback URL, respecting existing query params.
fn build_withdraw_callback_url(callback: &str, k1: &str, invoice: &str) -> String {
    let separator = if callback.contains('?') { '&' } else { '?' };
    format!("{}{}k1={}&pr={}", callback, separator, k1, invoice)
}

/// Convert an `lnurlw://` URI to its `http(s)://` equivalent (LUD-17): plain
/// `http` for a local or `.onion` host, `https` otherwise. Returns `None` for
/// anything else, including a URI without a host or with `user@` credentials,
/// which only serve to disguise the real host.
pub(crate) fn withdraw_uri_to_http(uri: &str) -> Option<String> {
    // Must start with the lnurlw scheme (case-insensitive). `get` rather than a
    // slice so a multi-byte char straddling the prefix returns None, not a panic.
    const PREFIX: &str = "lnurlw://";
    if !uri.get(..PREFIX.len())?.eq_ignore_ascii_case(PREFIX) {
        return None;
    }
    let rest = &uri[PREFIX.len()..];
    // Checked before parsing: for an `https` URL the parser skips extra slashes,
    // so `lnurlw:///withdraw` would come back with `withdraw` as its host.
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    let url = reqwest::Url::parse(&format!("https://{rest}")).ok()?;
    // Local hosts are re-parsed as http rather than switched with `set_scheme`:
    // the https parse already dropped an explicit `:443` as the default port,
    // so switching the scheme would silently move the request to port 80.
    let url = if url
        .host_str()
        .is_some_and(crate::nostr::is_local_or_onion_host)
    {
        reqwest::Url::parse(&format!("http://{rest}")).ok()?
    } else {
        url
    };
    if insecure_lnurl_reason(&url).is_some() {
        return None;
    }
    Some(url.to_string())
}

#[cfg(test)]
mod tests;
