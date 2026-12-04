//! FastRustDesk 1.8: account credentials on the client.
//!
//! * D02: the login request is sealed to the server key, the answer is sealed back
//!   to a one-shot reply key. Rust-side copies of the password are zeroized. Not
//!   wipeable: the Dart string, the FFI transfer buffer, and serde_json's internal
//!   scratch while parsing escaped strings.
//! * D19: signalling carries the separate `rdv_token`, never the API bearer.
//!
//! Compiled on every platform (unlike fast_api.rs), since iOS logs in too.

use hbb_common::{bail, config::LocalConfig, log, sealed, sodiumoxide::crypto::box_, ResultType};
use serde_json::{json, Map, Value};
use std::time::Duration;
use zeroize::Zeroize;

pub const OPT_RDV_TOKEN: &str = "fast-rdv-token";
pub const OPT_ACCESS_TOKEN: &str = "access_token";

/// D19 step 2: "p1" when the server takes one-time proofs (login answer
/// `rdv_proof`, or caps feature `p1` seen by fast_api).
pub const OPT_RDV_PROOF: &str = "fast-rdv-proof";
/// ListPeers proofs name this target.
pub const LIST_TARGET: &str = "*list";

/// D19: the credential PunchHole / RequestRelay / ListPeers carry for `target`
/// (the device asked for, or `LIST_TARGET`). Step 2: a fresh one-time proof
/// bound to `target` when the server supports it, so a captured message is
/// good for one use, for that device, for two minutes. Otherwise the raw rdv
/// token, or the API token for sessions signed in before 1.8. Call it for
/// every message sent: a proof must not be resent.
pub fn rdv_credential(target: &str) -> String {
    let rdv = LocalConfig::get_option(OPT_RDV_TOKEN);
    if !rdv.is_empty() && LocalConfig::get_option(OPT_RDV_PROOF) == "p1" {
        let nonce = hex(&hbb_common::sodiumoxide::randombytes::randombytes(16));
        return make_proof(&rdv, target, hbb_common::get_time() / 1000, &nonce);
    }
    pick_rdv_credential(rdv, LocalConfig::get_option(OPT_ACCESS_TOKEN))
}

fn pick_rdv_credential(rdv: String, api: String) -> String {
    if rdv.is_empty() {
        api
    } else {
        rdv
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// `p1:<kid>:<ts>:<nonce>:<mac>` (FastRDServer src/rdvproof.rs has the spec):
/// h = sha256(rdv), kid = hex(h[0..8]), k = sha256("FRD1K" || h),
/// mac = HMAC-SHA256(k, "FRD1P\n" target "\n" ts "\n" nonce).
pub fn make_proof(rdv: &str, target: &str, ts: i64, nonce: &str) -> String {
    use hbb_common::sodiumoxide::crypto::{auth::hmacsha256, hash::sha256};
    let h = sha256::hash(rdv.as_bytes()).0;
    let mut km = b"FRD1K".to_vec();
    km.extend_from_slice(&h);
    let k = hmacsha256::Key(sha256::hash(&km).0);
    let mac = hmacsha256::authenticate(format!("FRD1P\n{target}\n{ts}\n{nonce}").as_bytes(), &k);
    km.zeroize();
    format!("p1:{}:{ts}:{nonce}:{}", hex(&h[..8]), hex(&mac.0))
}

fn wipe_strings(v: &mut Value) {
    match v {
        Value::String(s) => s.zeroize(),
        Value::Array(a) => a.iter_mut().for_each(wipe_strings),
        Value::Object(m) => m.values_mut().for_each(wipe_strings),
        _ => {}
    }
}

/// `{"sealed": ...}` body for `/api/login`: the request fields plus `ts` and
/// `reply_pk`, sealed to the server's box key. Consumes and wipes `req_json`.
pub fn seal_login_request(
    req_json: &mut String,
    server_key_b64: &str,
    ts: i64,
) -> ResultType<(String, box_::PublicKey, box_::SecretKey)> {
    // Room for the parsed fields plus ts and reply_pk, so serialising never
    // reallocates and leaves an unwiped copy behind.
    let capacity = req_json.len() * 2 + 256;
    let parsed = serde_json::from_str::<Map<String, Value>>(req_json);
    req_json.zeroize();
    let mut map = parsed?;
    let server_pk = match sealed::server_box_pk(server_key_b64) {
        Ok(pk) => pk,
        Err(e) => {
            map.values_mut().for_each(wipe_strings);
            return Err(e);
        }
    };
    let (rpk, rsk) = sealed::gen_reply_keypair();
    map.insert("ts".to_owned(), json!(ts));
    map.insert("reply_pk".to_owned(), json!(sealed::encode_pk(&rpk)));
    let mut plain = Vec::with_capacity(capacity);
    let written = serde_json::to_writer(&mut plain, &map);
    map.values_mut().for_each(wipe_strings);
    if let Err(e) = written {
        plain.zeroize();
        return Err(e.into());
    }
    let sealed_b64 = sealed::seal_to(&plain, &server_pk);
    plain.zeroize();
    Ok((json!({ "sealed": sealed_b64 }).to_string(), rpk, rsk))
}

/// The server's answer in its usual plain shape: a sealed success is opened, a
/// plain JSON error is passed through, anything else becomes `{"error":...}`.
pub fn open_login_reply(
    status: u16,
    text: &str,
    rpk: &box_::PublicKey,
    rsk: &box_::SecretKey,
) -> String {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return json!({ "error": format!("HTTP {status}") }).to_string();
    };
    match v.get("sealed").and_then(|s| s.as_str()) {
        Some(s) => match sealed::open_with(s, rpk, rsk) {
            Ok(mut plain) => {
                let out = String::from_utf8_lossy(&plain).into_owned();
                plain.zeroize();
                out
            }
            Err(_) => json!({ "error": "bad sealed reply" }).to_string(),
        },
        None if v.is_object() => text.to_owned(),
        None => json!({ "error": format!("HTTP {status}") }).to_string(),
    }
}

/// D02: `main_fast_login`. Answers the same JSON the plain `/api/login` would
/// (including `rdv_token`), or `{"error": ...}`.
pub async fn login_sealed(mut req_json: String) -> String {
    match login_sealed_(&mut req_json).await {
        Ok(s) => s,
        Err(e) => {
            req_json.zeroize();
            log::warn!("fast login failed: {e}");
            json!({ "error": e.to_string() }).to_string()
        }
    }
}

async fn login_sealed_(req_json: &mut String) -> ResultType<String> {
    let key = crate::ui_interface::get_option("key");
    if key.is_empty() {
        req_json.zeroize();
        bail!("no server key configured");
    }
    let base = crate::ui_interface::get_api_server();
    if base.is_empty() {
        req_json.zeroize();
        bail!("no API server configured");
    }
    let url = format!("{}/api/login", base.trim_end_matches('/'));
    let (body, rpk, rsk) = seal_login_request(req_json, &key, sealed::now_secs())?;
    let resp = super::create_api_client_async(&url)?
        .post(&url)
        .header("Content-Type", "application/json")
        .body(body)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    let status = resp.status().as_u16();
    let text = resp.text().await?;
    Ok(open_login_reply(status, &text, &rpk, &rsk))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::sodiumoxide::crypto::sign;

    #[test]
    fn proof_matches_server_vector() {
        // Same vector as FastRDServer src/rdvproof.rs (checked there against an
        // independent Python implementation).
        assert_eq!(
            make_proof(
                "frd-test-rdv-token-0123456789abcdef",
                "123456789",
                1_800_000_000,
                "000102030405060708090a0b0c0d0e0f"
            ),
            "p1:956682efda64da51:1800000000:000102030405060708090a0b0c0d0e0f:0b67d0271db7678e3ecd215b48127bf4bbcf366857b1363587f7234f427121ab"
        );
    }

    #[test]
    fn rdv_credential_prefers_rdv_token() {
        assert_eq!(pick_rdv_credential("r".into(), "a".into()), "r");
        assert_eq!(pick_rdv_credential("".into(), "a".into()), "a");
        assert_eq!(pick_rdv_credential("".into(), "".into()), "");
    }

    /// Mock server: opens the request with its secret key, checks the added
    /// fields, seals an answer back to `reply_pk`.
    #[test]
    fn sealed_login_round_trip() {
        hbb_common::sodiumoxide::init().ok();
        let (spk, ssk) = sign::gen_keypair();
        let key = crate::encode64(spk.as_ref());
        let mut req = r#"{"username":"<user>","password":"<password>","id":"<id>"}"#.to_owned();
        let (body, rpk, rsk) = seal_login_request(&mut req, &key, 1_700_000_000).unwrap();
        assert!(req.is_empty(), "request string must be wiped");
        assert!(!body.contains("<password>"));

        let sealed_req = serde_json::from_str::<Value>(&body).unwrap()["sealed"]
            .as_str()
            .unwrap()
            .to_owned();
        let (bpk, bsk) = sealed::server_box_sk(&ssk).unwrap();
        let plain: Value =
            serde_json::from_slice(&sealed::open_with(&sealed_req, &bpk, &bsk).unwrap()).unwrap();
        assert_eq!(plain["username"], "<user>");
        assert_eq!(plain["password"], "<password>");
        assert_eq!(plain["ts"], 1_700_000_000);
        let reply_pk = sealed::decode_pk(plain["reply_pk"].as_str().unwrap()).unwrap();

        let answer = r#"{"type":"access_token","access_token":"<a>","rdv_token":"<r>"}"#;
        let wire = json!({ "sealed": sealed::seal_to(answer.as_bytes(), &reply_pk) }).to_string();
        assert_eq!(open_login_reply(200, &wire, &rpk, &rsk), answer);
    }

    #[test]
    fn login_reply_errors() {
        hbb_common::sodiumoxide::init().ok();
        let (rpk, rsk) = sealed::gen_reply_keypair();
        let err = r#"{"error":"Stale request"}"#;
        assert_eq!(open_login_reply(400, err, &rpk, &rsk), err);
        assert_eq!(
            open_login_reply(502, "<html>", &rpk, &rsk),
            r#"{"error":"HTTP 502"}"#
        );
        // Sealed to someone else's key.
        let (other, _) = sealed::gen_reply_keypair();
        let wire = json!({ "sealed": sealed::seal_to(b"{}", &other) }).to_string();
        assert!(open_login_reply(200, &wire, &rpk, &rsk).contains("bad sealed reply"));
    }

    #[test]
    fn bad_server_key_wipes_request() {
        let mut req = r#"{"password":"<password>"}"#.to_owned();
        assert!(seal_login_request(&mut req, "not-a-key", 1).is_err());
        assert!(req.is_empty());
    }
}
