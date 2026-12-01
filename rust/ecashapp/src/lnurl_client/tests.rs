use super::*;
use serde_json::json;

// --- parse_withdraw_response ---

#[test]
fn test_parse_valid_withdraw_response() {
    let resp = json!({
        "tag": "withdrawRequest",
        "callback": "https://example.com/withdraw",
        "k1": "abc123",
        "minWithdrawable": 1000,
        "maxWithdrawable": 100000,
        "defaultDescription": "Test withdraw"
    });
    let params = parse_withdraw_response(resp).unwrap();
    assert_eq!(params.callback, "https://example.com/withdraw");
    assert_eq!(params.k1, "abc123");
    assert_eq!(params.min_withdrawable_msats, 1000);
    assert_eq!(params.max_withdrawable_msats, 100000);
    assert_eq!(params.default_description, "Test withdraw");
}

#[test]
fn test_parse_withdraw_response_missing_description_defaults_empty() {
    let resp = json!({
        "tag": "withdrawRequest",
        "callback": "https://example.com/withdraw",
        "k1": "abc123",
        "minWithdrawable": 1000,
        "maxWithdrawable": 100000
    });
    let params = parse_withdraw_response(resp).unwrap();
    assert_eq!(params.default_description, "");
}

#[test]
fn test_parse_withdraw_response_server_error() {
    let resp = json!({
        "status": "ERROR",
        "reason": "card not found"
    });
    let err = parse_withdraw_response(resp).unwrap_err();
    assert!(err.to_string().contains("card not found"));
}

#[test]
fn test_parse_withdraw_response_wrong_tag() {
    let resp = json!({
        "tag": "payRequest",
        "callback": "https://example.com/pay",
        "k1": "abc123",
        "minWithdrawable": 1000,
        "maxWithdrawable": 100000
    });
    let err = parse_withdraw_response(resp).unwrap_err();
    assert!(err.to_string().contains("withdrawRequest"));
}

#[test]
fn test_parse_withdraw_response_missing_callback() {
    let resp = json!({
        "tag": "withdrawRequest",
        "k1": "abc123",
        "minWithdrawable": 1000,
        "maxWithdrawable": 100000
    });
    let err = parse_withdraw_response(resp).unwrap_err();
    assert!(err.to_string().contains("missing callback"));
}

// --- build_withdraw_callback_url ---

// --- check_withdraw_callback_response ---

#[test]
fn test_callback_response_ok_is_accepted() {
    assert!(check_withdraw_callback_response(&json!({"status": "OK"})).is_ok());
    assert!(check_withdraw_callback_response(&json!({"status": "ok"})).is_ok());
}

#[test]
fn test_callback_response_without_ok_status_is_rejected() {
    for resp in [
        json!({}),
        json!({"detail": "Not Found"}),
        json!({"error": "Rate limit exceeded"}),
        json!({"status": "PENDING"}),
        json!({"status": 1}),
    ] {
        let err = check_withdraw_callback_response(&resp).unwrap_err();
        assert!(
            err.to_string().contains("did not confirm"),
            "{resp} should be rejected, got: {err}"
        );
    }
}

#[test]
fn test_callback_response_excerpt_is_capped() {
    let resp = json!({"detail": "x".repeat(1000)});
    let err = check_withdraw_callback_response(&resp)
        .unwrap_err()
        .to_string();
    assert!(err.ends_with('\u{2026}'));
    assert!(err.len() < 300);
}

#[test]
fn test_callback_url_no_existing_params() {
    let url = build_withdraw_callback_url("https://example.com/withdraw", "mykey", "lnbc1invoice");
    assert_eq!(url, "https://example.com/withdraw?k1=mykey&pr=lnbc1invoice");
}

#[test]
fn test_callback_url_with_existing_params() {
    let url = build_withdraw_callback_url(
        "https://example.com/withdraw?foo=bar",
        "mykey",
        "lnbc1invoice",
    );
    assert_eq!(
        url,
        "https://example.com/withdraw?foo=bar&k1=mykey&pr=lnbc1invoice"
    );
}

// --- verify_invoice ---

fn signed_invoice(
    amount_msats: Option<u64>,
    currency: lightning_invoice::Currency,
) -> Bolt11Invoice {
    use bitcoin::hashes::{sha256, Hash as _};
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use lightning_invoice::{InvoiceBuilder, PaymentSecret};

    let secret_key = SecretKey::from_slice(&[0x11; 32]).expect("valid key");
    let builder = InvoiceBuilder::new(currency)
        .description("lnurl test".to_string())
        .payment_hash(sha256::Hash::hash(b"lnurl test payment hash"))
        .payment_secret(PaymentSecret([42u8; 32]))
        .current_timestamp()
        .min_final_cltv_expiry_delta(144);
    let builder = match amount_msats {
        Some(msats) => builder.amount_milli_satoshis(msats),
        None => builder,
    };
    builder
        .build_signed(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &secret_key))
        .expect("invoice builds")
}

#[test]
fn test_verify_invoice_accepts_exact_amount() {
    let invoice = signed_invoice(Some(10_000), lightning_invoice::Currency::Bitcoin);
    assert!(
        verify_invoice(&invoice, 10_000, Some(bitcoin::Network::Bitcoin)).is_ok(),
        "an invoice matching the request should be accepted"
    );
}

/// The H1 scenario: request 10 sats, server answers with an invoice for
/// 1000x that amount.
#[test]
fn test_verify_invoice_rejects_overcharge() {
    let invoice = signed_invoice(Some(10_000_000), lightning_invoice::Currency::Bitcoin);
    let err = verify_invoice(&invoice, 10_000, None).unwrap_err();
    assert_eq!(
        err,
        EcashAppError::LnurlAmountMismatch {
            requested_msats: 10_000,
            invoice_msats: 10_000_000,
        }
    );
}

#[test]
fn test_verify_invoice_rejects_undercharge() {
    let invoice = signed_invoice(Some(1_000), lightning_invoice::Currency::Bitcoin);
    let err = verify_invoice(&invoice, 10_000, None).unwrap_err();
    assert_eq!(
        err,
        EcashAppError::LnurlAmountMismatch {
            requested_msats: 10_000,
            invoice_msats: 1_000,
        }
    );
}

#[test]
fn test_verify_invoice_rejects_amountless() {
    let invoice = signed_invoice(None, lightning_invoice::Currency::Bitcoin);
    let err = verify_invoice(&invoice, 10_000, None).unwrap_err();
    assert!(
        matches!(err, EcashAppError::InvalidInvoice(msg) if msg.contains("no amount")),
        "an amountless invoice lets the gateway settle for any value"
    );
}

#[test]
fn test_verify_invoice_rejects_network_mismatch() {
    let invoice = signed_invoice(Some(10_000), lightning_invoice::Currency::Bitcoin);
    let err = verify_invoice(&invoice, 10_000, Some(bitcoin::Network::Signet)).unwrap_err();
    assert!(matches!(err, EcashAppError::InvalidInvoice(_)));
}

#[test]
fn test_verify_invoice_skips_network_check_when_unknown() {
    let invoice = signed_invoice(Some(10_000), lightning_invoice::Currency::Bitcoin);
    assert!(
        verify_invoice(&invoice, 10_000, None).is_ok(),
        "an unknown federation network must not block a correct invoice"
    );
}

// --- service_reason ---

#[test]
fn test_service_reason_extracts_lud06_error() {
    let resp = json!({"status": "ERROR", "reason": "user not found"});
    assert_eq!(service_reason(&resp).as_deref(), Some("user not found"));
}

#[test]
fn test_service_reason_ignores_status_case() {
    // LUD-06 spells it `ERROR`, but servers in the wild do not all shout.
    let resp = json!({"status": "Error", "reason": "recipient is offline"});
    assert_eq!(
        service_reason(&resp).as_deref(),
        Some("recipient is offline")
    );
}

#[test]
fn test_service_reason_ignores_success_responses() {
    let pay = json!({
        "tag": "payRequest",
        "callback": "https://example.com/cb",
        "metadata": "[]",
        "minSendable": 1000,
        "maxSendable": 100000
    });
    assert_eq!(service_reason(&pay), None);

    // An explicit OK must not be mistaken for a failure either.
    let ok = json!({"status": "OK", "reason": "ignored"});
    assert_eq!(service_reason(&ok), None);
}

#[test]
fn test_service_reason_needs_usable_text() {
    // Nothing worth reporting: the caller keeps its own generic message.
    for resp in [
        json!({"status": "ERROR"}),
        json!({"status": "ERROR", "reason": ""}),
        json!({"status": "ERROR", "reason": "   \n  "}),
        json!({"status": "ERROR", "reason": 42}),
    ] {
        assert_eq!(service_reason(&resp), None, "{resp}");
    }

    // Not an object at all.
    assert_eq!(service_reason(&json!("ERROR")), None);
}

#[test]
fn test_service_reason_flattens_whitespace_and_control_chars() {
    // A server must not be able to forge line breaks in the app log.
    let resp = json!({"status": "ERROR", "reason": "  line one\n\n\tline two \r\n"});
    assert_eq!(service_reason(&resp).as_deref(), Some("line one line two"));
}

#[test]
fn test_service_reason_truncates_long_text() {
    let resp = json!({"status": "ERROR", "reason": "x".repeat(REASON_MAX_LEN + 50)});
    let reason = service_reason(&resp).unwrap();
    assert_eq!(reason.chars().count(), REASON_MAX_LEN + 1);
    assert!(reason.ends_with('\u{2026}'));
}

#[test]
fn test_service_reason_truncates_on_a_char_boundary() {
    // Cutting a multi-byte reason mid-character would panic on the slice.
    let resp = json!({"status": "ERROR", "reason": "é".repeat(REASON_MAX_LEN + 10)});
    let reason = service_reason(&resp).unwrap();
    assert_eq!(reason.chars().count(), REASON_MAX_LEN + 1);
}

// -- lnurlw:// tests -------------------------------------------------------

#[test]
fn withdraw_uri_to_http_normal_host_uses_https() {
    let result = withdraw_uri_to_http("lnurlw://pay.example.com/withdraw?k1=abc");
    assert_eq!(
        result,
        Some("https://pay.example.com/withdraw?k1=abc".to_string())
    );
}

#[test]
fn withdraw_uri_to_http_localhost_uses_http() {
    let result = withdraw_uri_to_http("lnurlw://localhost:8080/withdraw?k1=abc");
    assert_eq!(
        result,
        Some("http://localhost:8080/withdraw?k1=abc".to_string())
    );
}

#[test]
fn withdraw_uri_to_http_loopback_uses_http() {
    let result = withdraw_uri_to_http("lnurlw://127.0.0.1:9000/path?k1=abc");
    assert_eq!(
        result,
        Some("http://127.0.0.1:9000/path?k1=abc".to_string())
    );
}

#[test]
fn withdraw_uri_to_http_android_emulator_uses_http() {
    let result = withdraw_uri_to_http("lnurlw://10.0.2.2:9000/path?k1=abc");
    assert_eq!(result, Some("http://10.0.2.2:9000/path?k1=abc".to_string()));
}

#[test]
fn withdraw_uri_to_http_onion_uses_http() {
    let result = withdraw_uri_to_http("lnurlw://abc.onion/withdraw?k1=abc");
    assert_eq!(result, Some("http://abc.onion/withdraw?k1=abc".to_string()));
}

#[test]
fn withdraw_uri_to_http_keeps_explicit_ports() {
    // `:443` is the https default, so it must survive the switch to http
    // rather than being dropped and turning into port 80.
    assert_eq!(
        withdraw_uri_to_http("lnurlw://localhost:443/withdraw?k1=abc"),
        Some("http://localhost:443/withdraw?k1=abc".to_string())
    );
    assert_eq!(
        withdraw_uri_to_http("lnurlw://localhost/withdraw?k1=abc"),
        Some("http://localhost/withdraw?k1=abc".to_string())
    );
    assert_eq!(
        withdraw_uri_to_http("lnurlw://pay.example.com:80/withdraw?k1=abc"),
        Some("https://pay.example.com:80/withdraw?k1=abc".to_string())
    );
}

#[test]
fn withdraw_uri_to_http_wrong_scheme_returns_none() {
    assert!(withdraw_uri_to_http("lnurl://example.com/withdraw").is_none());
    assert!(withdraw_uri_to_http("https://example.com/withdraw").is_none());
}

#[test]
fn withdraw_uri_to_http_uppercase_scheme_is_accepted() {
    // Hosts are case-insensitive, and URL parsing lowercases them.
    let result = withdraw_uri_to_http("LNURLW://Pay.Example.com/w?k1=abc");
    assert_eq!(result, Some("https://pay.example.com/w?k1=abc".to_string()));
}

#[test]
fn withdraw_uri_to_http_uppercase_local_host_uses_http() {
    let result = withdraw_uri_to_http("LNURLW://LOCALHOST:8080/w?k1=abc");
    assert_eq!(result, Some("http://localhost:8080/w?k1=abc".to_string()));
}

#[test]
fn withdraw_uri_to_http_short_input_returns_none() {
    assert!(withdraw_uri_to_http("lnurlw:").is_none());
    assert!(withdraw_uri_to_http("").is_none());
}

// --- redact_request_error ---

/// A real reqwest error whose URL carries Boltcard-style secrets. Port 1 on
/// loopback refuses the connection immediately, so no network is involved.
async fn failed_request(url: &str) -> reqwest::Error {
    crate::net::http_client()
        .get(url)
        .send()
        .await
        .expect_err("nothing listens on port 1")
}

const SECRET_URL: &str = "http://127.0.0.1:1/boltcard?p=SECRETP0000&c=SECRETC0000&k1=SECRETK1";

#[tokio::test]
async fn test_redacted_request_error_drops_the_url_secrets() {
    let error = failed_request(SECRET_URL).await;
    // Guards the premise: without redaction, reqwest leaks the query.
    assert!(error.to_string().contains("SECRETP0000"), "{error}");

    let message = redact_request_error(SECRET_URL, error);

    assert!(!message.contains("SECRET"), "{message}");
    assert!(message.contains("host 127.0.0.1"), "{message}");
}

#[tokio::test]
async fn test_fetch_json_error_does_not_leak_the_url() {
    let error = fetch_json(SECRET_URL)
        .await
        .expect_err("nothing listens on port 1");
    let message = error.to_string();
    assert!(!message.contains("SECRET"), "{message}");
}

#[tokio::test]
async fn test_fetch_withdraw_params_error_does_not_leak_the_url() {
    let error = fetch_withdraw_params(SECRET_URL)
        .await
        .expect_err("nothing listens on port 1");
    // `{:#}` includes the whole cause chain, as the bridge does.
    let message = format!("{error:#} {error:?}");
    assert!(!message.contains("SECRET"), "{message}");
}

#[test]
fn withdraw_uri_to_http_uses_http_for_any_local_network_host() {
    // The same hosts relays may reach over ws://, not just loopback.
    let result = withdraw_uri_to_http("lnurlw://192.168.1.10:5000/w?k1=abc");
    assert_eq!(result.as_deref(), Some("http://192.168.1.10:5000/w?k1=abc"));
    let result = withdraw_uri_to_http("lnurlw://lnbits.local/w?k1=abc");
    assert_eq!(result.as_deref(), Some("http://lnbits.local/w?k1=abc"));
}

#[test]
fn withdraw_uri_to_http_rejects_credentials_that_disguise_the_host() {
    // A ':'-split host check reads this as `localhost` and downgrades
    // evil.example.com to plain http://.
    assert!(withdraw_uri_to_http("lnurlw://localhost:x@evil.example.com/w?k1=abc").is_none());
    assert!(withdraw_uri_to_http("lnurlw://user@pay.example.com/w?k1=abc").is_none());
}

#[test]
fn withdraw_uri_to_http_rejects_a_missing_host() {
    assert!(withdraw_uri_to_http("lnurlw:///withdraw?k1=abc").is_none());
    assert!(withdraw_uri_to_http("lnurlw://").is_none());
}

// --- LNURL URL policy ---

#[test]
fn test_check_lnurl_url_accepts_https_and_local_http() {
    for url in [
        "https://pay.example.com/.well-known/lnurlp/alice",
        "http://localhost:5000/lnurlp",
        "http://10.0.2.2:5000/lnurlp",
        "http://192.168.1.10:5000/lnurlp",
        "http://lnbits.local/lnurlp",
        "http://abc.onion/lnurlp",
    ] {
        assert!(check_lnurl_url(url).is_ok(), "{url}");
    }
}

#[test]
fn test_check_lnurl_url_rejects_everything_else() {
    for url in [
        "http://pay.example.com/lnurlp",
        "http://8.8.8.8/lnurlp",
        "ftp://pay.example.com/lnurlp",
        "lnurlw://pay.example.com/lnurlp",
        "https://user:pass@pay.example.com/lnurlp",
        "https://localhost:x@evil.example.com/lnurlp",
        "http://user@localhost:5000/lnurlp",
        "not a url",
    ] {
        assert!(check_lnurl_url(url).is_err(), "{url}");
    }
}

#[test]
fn test_check_lnurl_url_error_does_not_echo_the_url() {
    let error = check_lnurl_url("http://pay.example.com/w?k1=SECRETK1").unwrap_err();
    assert!(!error.contains("SECRET"), "{error}");
}

#[tokio::test]
async fn test_fetch_json_refuses_public_http_before_sending() {
    // A bech32 LNURL can decode to any URL. `.invalid` never resolves, so an
    // error naming https:// proves the request was never attempted.
    let error = fetch_json("http://pay.invalid/lnurlp?k1=SECRETK1")
        .await
        .expect_err("public plain http is refused");
    let message = error.to_string();
    assert!(message.contains("https://"), "{message}");
    assert!(!message.contains("SECRET"), "{message}");
}

#[tokio::test]
async fn test_fetch_withdraw_params_refuses_public_http_before_sending() {
    let error = fetch_withdraw_params("http://pay.invalid/boltcard?p=SECRETP0000")
        .await
        .expect_err("public plain http is refused");
    let message = format!("{error:#}");
    assert!(message.contains("https://"), "{message}");
    assert!(!message.contains("SECRET"), "{message}");
}

#[tokio::test]
async fn test_fetch_withdraw_params_converts_an_lnurlw_uri() {
    // Deep links pass the raw URI. A local host becomes plain http://, so the
    // request is attempted (port 1 refuses it) rather than refused for its
    // scheme.
    let error = fetch_withdraw_params("lnurlw://127.0.0.1:1/boltcard?p=SECRETP0000")
        .await
        .expect_err("nothing listens on port 1");
    let message = format!("{error:#}");
    assert!(message.contains("LNURLw request failed"), "{message}");
    assert!(!message.contains("SECRET"), "{message}");
}

/// Serve one plain-HTTP request on loopback, answering with a redirect to
/// `location`. Returns the URL to request.
fn serve_one_redirect(location: &'static str) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("bound address").port();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(response.as_bytes());
    });
    format!("http://127.0.0.1:{port}/start")
}

#[tokio::test]
async fn test_lnurl_client_refuses_a_redirect_to_public_http() {
    // The first hop is plain HTTP on loopback, which is allowed, so no TLS
    // server is needed. `.invalid` never resolves, so the refusal happens
    // before any connection to the redirect target.
    let url = serve_one_redirect("http://pay.invalid/next?k1=SECRETK1");

    let error = lnurl_http_client()
        .get(&url)
        .send()
        .await
        .expect_err("the redirect to public http:// is refused");

    assert!(error.is_redirect(), "{error:?}");
    let message = redact_request_error(&url, error);
    assert!(message.contains("LNURL must use https://"), "{message}");
    assert!(!message.contains("SECRET"), "{message}");
}

#[tokio::test]
async fn test_lnurl_client_refuses_a_redirect_with_credentials() {
    let url = serve_one_redirect("https://localhost:x@evil.example.com/next");

    let error = lnurl_http_client()
        .get(&url)
        .send()
        .await
        .expect_err("the redirect carrying credentials is refused");

    assert!(error.is_redirect(), "{error:?}");
    let message = redact_request_error(&url, error);
    assert!(
        message.contains("must not contain credentials"),
        "{message}"
    );
}
