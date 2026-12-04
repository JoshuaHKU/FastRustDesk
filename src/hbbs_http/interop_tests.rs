//! FastRustDesk 1.8 <-> FastRDServer 1.8 runtime interop test (manual).
//!
//! `#[ignore]`d: it needs a running FastRDServer 1.8 and a client built with
//! `FAST_API_CA` set to the PEM of the CA that signed the server certificate.
//! Driven phase by phase by an external script (server restarts and database
//! checks happen between phases). Everything comes from the environment:
//!
//! * `INTEROP_APP_NAME`  must start with `FastRDInterop`; replaces APP_NAME before
//!   any config access, so the real FastRustDesk / RustDesk config is never read
//!   or written.
//! * `INTEROP_HOME`      the config file must live under this directory (run the
//!   test binary with `HOME` pointing at a scratch directory).
//! * `INTEROP_PHASE`     reg | main | bearer | sync | strict
//! * `INTEROP_RENDEZVOUS` e.g. `localhost:52216`; `INTEROP_SERVER_KEY` the server's
//!   `id_ed25519.pub`; `INTEROP_WRONG_KEY` any other valid ed25519 public key.
//! * `INTEROP_USER` / `INTEROP_PASS` an account on that server.
//! * `INTEROP_OUT`       directory for hand-over files (tokens, sealed body).
//!
//! It calls the real client functions (caps probe, sealed login, signed POST,
//! bind / pending-intent bookkeeping, heartbeat fields, the sync loop) rather than
//! re-implementing them. Results are printed as `CHECK <name> PASS|FAIL <detail>`.

use super::*;
use hbb_common::{
    config::{Config, LocalConfig, APP_NAME},
    protobuf::Message as _,
    rendezvous_proto::*,
    tokio,
    udp::FramedSocket,
};
use std::path::PathBuf;

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k} not set"))
}

struct Checks {
    failed: Vec<String>,
}

impl Checks {
    fn check(&mut self, name: &str, ok: bool, detail: impl std::fmt::Display) {
        println!("CHECK {name} {} {detail}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            self.failed.push(name.to_owned());
        }
    }
}

fn out_file(name: &str) -> PathBuf {
    PathBuf::from(env("INTEROP_OUT")).join(name)
}

/// Isolate the config before anything touches it. Panics (stopping the test)
/// if the config path is not the scratch one.
fn isolate() {
    let app = env("INTEROP_APP_NAME");
    assert!(
        app.starts_with("FastRDInterop"),
        "INTEROP_APP_NAME must start with FastRDInterop"
    );
    *APP_NAME.write().unwrap() = app.clone();
    let home = PathBuf::from(env("INTEROP_HOME"));
    let f = Config::file();
    println!("INTEROP config file: {}", f.display());
    assert!(f.starts_with(&home), "config {f:?} is not under {home:?}");
    assert!(f.to_string_lossy().contains(&app));
    assert!(!f.to_string_lossy().contains("com.carriez.FastRustDesk"));
    hbb_common::sodiumoxide::init().ok();
}

fn set_server(key: &str) {
    Config::set_option(
        "custom-rendezvous-server".to_owned(),
        env("INTEROP_RENDEZVOUS"),
    );
    Config::set_option("key".to_owned(), key.to_owned());
    Config::set_option("api-server".to_owned(), String::new());
    crate::ui_interface::refresh_options();
    forget_caps();
}

fn login_req() -> String {
    json!({
        "username": env("INTEROP_USER"),
        "password": env("INTEROP_PASS"),
        "id": Config::get_id(),
        "uuid": crate::encode64(hbb_common::get_uuid()),
        "type": "account",
        "deviceInfo": {"os": "macos", "type": "client", "name": "interop"},
    })
    .to_string()
}

/// The real FFI login path (`main_fast_login` -> `login_sealed`), then what
/// Dart's `storeLoginTokens` stores.
async fn login(c: &mut Checks, tag: &str) -> (String, String) {
    let ans = crate::hbbs_http::fast_auth::login_sealed(login_req()).await;
    let v: Value = serde_json::from_str(&ans).unwrap_or(json!({}));
    let api = v["access_token"].as_str().unwrap_or("").to_owned();
    let rdv = v["rdv_token"].as_str().unwrap_or("").to_owned();
    c.check(
        &format!("{tag}.sealed_login"),
        v["type"] == "access_token" && api.len() == 64 && rdv.len() == 64 && api != rdv,
        format!(
            "type={} access_token.len={} rdv_token.len={} error={}",
            v["type"],
            api.len(),
            rdv.len(),
            v["error"]
        ),
    );
    LocalConfig::set_option("access_token".to_owned(), api.clone());
    LocalConfig::set_option(
        crate::hbbs_http::fast_auth::OPT_RDV_TOKEN.to_owned(),
        rdv.clone(),
    );
    LocalConfig::set_option(crate::hbbs_http::fast_auth::OPT_RDV_PROOF.to_owned(), "".to_owned());
    c.check(
        &format!("{tag}.rdv_credential"),
        crate::hbbs_http::fast_auth::rdv_credential("123456789") == rdv,
        "signalling credential = rdv_token (no proof support recorded)",
    );
    c.check(
        &format!("{tag}.rdv_proof_flag"),
        v["rdv_proof"] == "p1",
        "login answer offers one-time proofs (D19 step 2)",
    );
    LocalConfig::set_option(crate::hbbs_http::fast_auth::OPT_RDV_PROOF.to_owned(), "p1".to_owned());
    let p = crate::hbbs_http::fast_auth::rdv_credential("123456789");
    c.check(
        &format!("{tag}.rdv_proof"),
        p.starts_with("p1:") && p != crate::hbbs_http::fast_auth::rdv_credential("123456789"),
        "with proofs on, every call gives a fresh p1 proof",
    );
    LocalConfig::set_option(crate::hbbs_http::fast_auth::OPT_RDV_PROOF.to_owned(), "".to_owned());
    (api, rdv)
}

/// The heartbeat as `sync.rs` assembles its binding part, posted with the real
/// signed client; a verified answer's `bind_seq_stored` goes to `note_bind_stored`.
async fn heartbeat() -> (SignedResponse, Value) {
    let base = base_url();
    let (bind_action, bind_seq, account_token) = heartbeat_bind_fields();
    let mut v = json!({"id": Config::get_id(), "ver": 1, "modified_at": 0});
    if let Some(a) = &bind_action {
        v["bind_action"] = json!(a);
    }
    v["account_token"] = json!(account_token);
    v["bind_seq"] = json!(bind_seq);
    let sent = v.clone();
    let r = post_signed(&format!("{base}/api/heartbeat"), v.to_string())
        .await
        .expect("heartbeat transport");
    if r.status == 200 && r.verified {
        if let Some(s) = serde_json::from_str::<Value>(&r.body)
            .ok()
            .and_then(|b| b["bind_seq_stored"].as_u64())
        {
            note_bind_stored(s);
        }
    }
    (r, sent)
}

/// What `local_bind` / `gui_bind` do around the transport: record the intent,
/// call the bind, clear the pending record on an acknowledgement.
async fn bind_now(action: &str) -> (PendingBind, Value) {
    let token = if action == "bind" {
        LocalConfig::get_option("access_token")
    } else {
        String::new()
    };
    let p = begin_bind(action);
    let r = bind_result_json(bind(&p.action, &token, p.seq).await, p.seq);
    (p, serde_json::from_str(&r).unwrap_or(json!({})))
}

fn pending() -> Option<PendingBind> {
    PendingBind::parse(&LocalConfig::get_option(OPT_BIND_PENDING))
}

/// RegisterPk exactly as `RendezvousMediator::register_pk` builds it, over UDP.
async fn register_pk(account_token: &str) -> Option<i32> {
    let addr: std::net::SocketAddr = {
        let rv = env("INTEROP_RENDEZVOUS").replace("localhost", "127.0.0.1");
        rv.parse().expect("rendezvous addr")
    };
    let mut sock = FramedSocket::new("127.0.0.1:0").await.expect("udp socket");
    let mut msg = RendezvousMessage::new();
    msg.set_register_pk(RegisterPk {
        id: Config::get_id(),
        uuid: hbb_common::get_uuid().into(),
        pk: Config::get_key_pair().1.into(),
        no_register_device: Config::no_register_device(),
        hostname: crate::common::hostname(),
        platform: crate::common::whoami_platform(),
        account_token: account_token.to_owned(),
        ..Default::default()
    });
    sock.send(&msg, addr).await.expect("udp send");
    if let Some(Ok((data, _))) = sock.next_timeout(3000).await {
        if let Ok(m) = RendezvousMessage::parse_from_bytes(&data) {
            if let Some(rendezvous_message::Union::RegisterPkResponse(r)) = m.union {
                return Some(r.result.value());
            }
        }
    }
    None
}

/// A device-signed POST with full control of the headers, for the checks that
/// need the raw response (FRD2R tampering, 1.7-style no-nonce requests).
async fn raw_signed(
    path: &str,
    body: &str,
    nonce: Option<&str>,
) -> (u16, reqwest::header::HeaderMap, String) {
    let url = format!("{}{path}", base_url());
    let (id, ts, sig) = sign_request("POST", path, body.as_bytes()).unwrap();
    let mut rb = crate::hbbs_http::create_api_client_async(&url)
        .unwrap()
        .post(&url)
        .header("Content-Type", "application/json")
        .header("X-Fast-Id", id)
        .header("X-Fast-Ts", ts)
        .header("X-Fast-Sig", sig);
    if let Some(n) = nonce {
        rb = rb.header("X-Fast-Nonce", n);
    }
    let r = rb.body(body.to_owned()).send().await.unwrap();
    let st = r.status().as_u16();
    let h = r.headers().clone();
    (st, h, r.text().await.unwrap_or_default())
}

async fn bearer(method: &str, path: &str, token: &str) -> (u16, String) {
    let url = format!("{}{path}", base_url());
    let c = crate::hbbs_http::create_api_client_async(&url).unwrap();
    let rb = if method == "POST" {
        c.post(&url)
            .header("Content-Type", "application/json")
            .body("{}")
    } else {
        c.get(&url)
    };
    match rb
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
    {
        Ok(r) => (r.status().as_u16(), r.text().await.unwrap_or_default()),
        Err(e) => (0, e.to_string()),
    }
}

async fn phase_reg(c: &mut Checks) {
    set_server(&env("INTEROP_SERVER_KEY"));
    let r = register_pk("").await;
    c.check(
        "reg.register_pk",
        r == Some(register_pk_response::Result::OK as i32),
        format!("RegisterPkResponse.result={r:?} id={}", Config::get_id()),
    );
    std::fs::write(
        out_file("device.json"),
        json!({
            "id": Config::get_id(),
            "pk": crate::encode64(Config::get_key_pair().1),
        })
        .to_string(),
    )
    .unwrap();
}

async fn phase_main(c: &mut Checks) {
    let key = env("INTEROP_SERVER_KEY");
    set_server(&key);
    let base = base_url();
    let want = format!(
        "https://{}",
        crate::increase_port(&env("INTEROP_RENDEZVOUS"), 4)
    );
    c.check("a.base_url", base == want, format!("base_url()={base}"));
    c.check(
        "a.ui_api_server",
        crate::ui_interface::get_api_server() == want,
        crate::ui_interface::get_api_server(),
    );
    // Legacy explicit api-server (1.7's derived plain URL) is treated as unset.
    let legacy = format!(
        "http://{}",
        crate::increase_port(&env("INTEROP_RENDEZVOUS"), -2)
    );
    Config::set_option("api-server".to_owned(), legacy.clone());
    c.check(
        "a.legacy_api_server_ignored",
        base_url() == want,
        format!("api-server={legacy} -> {}", base_url()),
    );
    Config::set_option("api-server".to_owned(), String::new());

    // a. caps
    let caps = caps_for(&base).await;
    let feats = caps
        .as_ref()
        .map(|c| c.features.clone())
        .unwrap_or_default();
    c.check(
        "a.caps",
        caps.as_ref().map(|c| c.api >= 4).unwrap_or(false)
            && ["sig2", "bind", "rdv", "tls", "heartbeat"]
                .iter()
                .all(|f| feats.iter().any(|x| x == f)),
        format!("api={:?} features={feats:?}", caps.as_ref().map(|c| c.api)),
    );
    // Negative: configured key is someone else's -> signature fails -> no caps.
    set_server(&env("INTEROP_WRONG_KEY"));
    let bad = caps_for(&base).await;
    c.check(
        "a.caps_wrong_key_rejected",
        bad.is_none(),
        format!("caps with wrong key: {bad:?}"),
    );
    set_server(&key);
    c.check(
        "a.caps_again",
        caps_for(&base).await.is_some(),
        "right key again",
    );

    // b. sealed login; hand a separate sealed body to the driver for replay checks.
    let (api, rdv) = login(c, "b").await;
    let mut req = login_req();
    let (body, _, _) = crate::hbbs_http::fast_auth::seal_login_request(
        &mut req,
        &key,
        hbb_common::sealed::now_secs(),
    )
    .unwrap();
    std::fs::write(out_file("sealed_login_body.json"), body).unwrap();

    // c. bind flow: login -> pending -> /api/fast/bind -> ack.
    let (p, r) = bind_now("bind").await;
    c.check(
        "c.bind",
        r["ok"] == true
            && r["bound"] == true
            && r["stored"].as_u64() == Some(p.seq)
            && pending().is_none(),
        format!("seq={} answer={r} pending_after={:?}", p.seq, pending()),
    );
    // Heartbeat without pending: current seq, token, no bind_action; server stored == seq.
    let (hb, sent) = heartbeat().await;
    let hbv: Value = serde_json::from_str(&hb.body).unwrap_or(json!({}));
    c.check(
        "c.heartbeat_frd2r",
        hb.status == 200
            && hb.verified
            && sent.get("bind_action").is_none()
            && sent["bind_seq"].as_u64() == Some(p.seq)
            && hbv["bind_seq_stored"].as_u64() == Some(p.seq),
        format!(
            "status={} verified={} sent_bind_seq={} bind_seq_stored={}",
            hb.status, hb.verified, sent["bind_seq"], hbv["bind_seq_stored"]
        ),
    );
    std::fs::write(
        out_file("tokens.json"),
        json!({"api": api, "rdv": rdv}).to_string(),
    )
    .unwrap();

    // FRD2R bound to nonce and device id: tamper either and the client rejects it.
    let nonce = new_nonce();
    let body = json!({"id": Config::get_id(), "ver": 1}).to_string();
    let (st, h, rb) = raw_signed("/api/heartbeat", &body, Some(&nonce)).await;
    let g = |k: &str| {
        h.get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    let (ts, sig) = (g("x-fast-ts"), g("x-fast-sig"));
    let id = Config::get_id();
    let ok = verify_server_v2("/api/heartbeat", &ts, &id, &nonce, &sig, rb.as_bytes());
    let bad_nonce = verify_server_v2(
        "/api/heartbeat",
        &ts,
        &id,
        &new_nonce(),
        &sig,
        rb.as_bytes(),
    );
    let bad_id = verify_server_v2(
        "/api/heartbeat",
        &ts,
        "123456789",
        &nonce,
        &sig,
        rb.as_bytes(),
    );
    let as_v1 = verify_server("/api/heartbeat", &ts, &sig, rb.as_bytes());
    c.check(
        "c.frd2r_binding",
        st == 200 && g("x-fast-sig-v") == "2" && ok && !bad_nonce && !bad_id && !as_v1,
        format!("status={st} sig-v={} ok={ok} wrong_nonce={bad_nonce} wrong_id={bad_id} as_frd1r={as_v1}", g("x-fast-sig-v")),
    );

    // h. 1.7 style: signed, no nonce, no bind fields -> FRD1R, binding untouched.
    let (st, h, rb) = raw_signed("/api/heartbeat", &body, None).await;
    let g = |k: &str| {
        h.get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    let v1 = verify_server(
        "/api/heartbeat",
        &g("x-fast-ts"),
        &g("x-fast-sig"),
        rb.as_bytes(),
    );
    c.check(
        "h.v17_heartbeat_frd1r",
        st == 200 && g("x-fast-sig-v").is_empty() && v1,
        format!(
            "status={st} sig-v='{}' frd1r_verified={v1} body={rb}",
            g("x-fast-sig-v")
        ),
    );
    // h. RegisterPk with an empty token (what 1.8 sends) keeps the binding.
    let r = register_pk("").await;
    c.check(
        "h.register_pk_empty_token",
        r == Some(register_pk_response::Result::OK as i32),
        format!("result={r:?} (driver: binding unchanged)"),
    );
    std::fs::write(out_file("after_main_bind.marker"), p.seq.to_string()).unwrap();

    // Stale seq -> 409 stale_seq (signed FRD2R) -> client treats as acknowledged.
    let stale = p.seq - 5;
    let (st, h, rb) = raw_signed(
        "/api/fast/bind",
        &bind_body("bind", &api, stale),
        Some(&new_nonce()),
    )
    .await;
    c.check(
        "c.stale_seq_409",
        st == 409
            && rb.contains("stale_seq")
            && rb.contains(&format!("\"bind_seq_stored\":{}", p.seq))
            && h.get("x-fast-sig-v").is_some(),
        format!("status={st} body={rb}"),
    );
    let r = bind("unbind", "", stale).await;
    c.check(
        "c.stale_seq_client",
        r.as_ref().map(|(_, s)| *s == p.seq).unwrap_or(false),
        format!("bind(unbind, stale)={r:?} (409 with stored >= seq is an ack, no state change)"),
    );
    // Seq far in the future -> 400 bad_seq; heartbeat with it -> binding part ignored.
    let future = now_secs() as u64 + 200_000;
    let (st, _, rb) = raw_signed(
        "/api/fast/bind",
        &bind_body("unbind", "", future),
        Some(&new_nonce()),
    )
    .await;
    c.check(
        "c.future_seq_400",
        st == 400 && rb.contains("bad_seq"),
        format!("status={st} body={rb}"),
    );
    let body = json!({"id": id, "bind_action": "unbind", "bind_seq": future, "account_token": ""})
        .to_string();
    let (st, _, rb) = raw_signed("/api/heartbeat", &body, Some(&new_nonce())).await;
    let stored = serde_json::from_str::<Value>(&rb)
        .ok()
        .and_then(|v| v["bind_seq_stored"].as_u64());
    c.check(
        "c.future_seq_heartbeat_ignored",
        st == 200 && stored == Some(p.seq),
        format!("status={st} bind_seq_stored={stored:?} (want {})", p.seq),
    );
    let (_, r) = bind_now("bind").await;
    c.check(
        "c.still_bound",
        r["bound"] == true,
        format!("re-bind answer={r}"),
    );

    // B1 race: a delayed bind call, then logout's unbind intent rides a heartbeat
    // that arrives first; the late bind gets 409 and the device stays unbound.
    let late = begin_bind("bind");
    let unbind = begin_bind("unbind");
    let (hb, sent) = heartbeat().await;
    let hbv: Value = serde_json::from_str(&hb.body).unwrap_or(json!({}));
    c.check(
        "c.b1_heartbeat_unbind",
        hb.verified
            && sent["bind_action"] == "unbind"
            && sent["account_token"] == ""
            && sent["bind_seq"].as_u64() == Some(unbind.seq)
            && hbv["bind_seq_stored"].as_u64() == Some(unbind.seq),
        format!("sent={sent} stored={}", hbv["bind_seq_stored"]),
    );
    let r = bind(&late.action, &api, late.seq).await;
    let rj = bind_result_json(r, late.seq);
    let rv: Value = serde_json::from_str(&rj).unwrap();
    c.check(
        "c.b1_late_bind_409",
        rv["ok"] == true && rv["stored"].as_u64() == Some(unbind.seq) && pending().is_none(),
        format!(
            "late bind seq={} -> {rj}; pending_after={:?}",
            late.seq,
            pending()
        ),
    );
    c.check(
        "c.b1_late_bind_reports_bound",
        rv["bound"] == false,
        format!(
            "bound={} although the server stored a newer unbind (see report)",
            rv["bound"]
        ),
    );
    let (hb, sent) = heartbeat().await;
    c.check(
        "c.b1_after_no_pending",
        hb.verified
            && sent.get("bind_action").is_none()
            && sent["bind_seq"].as_u64() == Some(unbind.seq),
        format!("sent={sent}"),
    );
    // Last: bind() remembers the seq it was handed (BIND_MEM), so a rejected
    // future seq would ride every later heartbeat of this process.
    let r = bind("unbind", "", future).await;
    c.check(
        "c.future_seq_client",
        r.is_err(),
        format!("bind(unbind, now+200000)={r:?}"),
    );
    std::fs::write(
        out_file("main.json"),
        json!({"unbind_seq": unbind.seq, "id": id}).to_string(),
    )
    .unwrap();
}

async fn phase_bearer(c: &mut Checks) {
    set_server(&env("INTEROP_SERVER_KEY"));
    let t: Value =
        serde_json::from_str(&std::fs::read_to_string(out_file("tokens.json")).unwrap()).unwrap();
    let (api, rdv) = (
        t["api"].as_str().unwrap().to_owned(),
        t["rdv"].as_str().unwrap().to_owned(),
    );
    // The real FFI helper for /api/fast/* with the stored access_token.
    LocalConfig::set_option("access_token".to_owned(), api.clone());
    let r = user_api(r#"{"method":"GET","path":"/api/fast/notify"}"#).await;
    c.check(
        "d.user_api_api_token",
        r["status"] == 200,
        format!("user_api GET /api/fast/notify -> {r}"),
    );
    LocalConfig::set_option("access_token".to_owned(), rdv.clone());
    let r = user_api(r#"{"method":"GET","path":"/api/fast/notify"}"#).await;
    c.check(
        "d.user_api_rdv_token_401",
        r["status"] == 401,
        format!("rdv as bearer -> {r}"),
    );
    LocalConfig::set_option("access_token".to_owned(), api.clone());
    let (s, b) = bearer("POST", "/api/currentUser", &api).await;
    c.check(
        "d.current_user_api",
        s == 200 && b.contains(&env("INTEROP_USER")),
        format!("{s} {b}"),
    );
    let (s, b) = bearer("POST", "/api/currentUser", &rdv).await;
    c.check("d.current_user_rdv_401", s == 401, format!("{s} {b}"));
    let (s, b) = bearer("POST", "/api/logout", &rdv).await;
    let (s2, _) = bearer("POST", "/api/currentUser", &api).await;
    c.check(
        "d.logout_rdv_noop",
        s == 200 && s2 == 200,
        format!("logout(rdv)={s} {b}; api still valid={s2}"),
    );
    std::fs::write(out_file("bearer_before_logout.marker"), "1").unwrap();
}

async fn phase_bearer2(c: &mut Checks) {
    set_server(&env("INTEROP_SERVER_KEY"));
    let t: Value =
        serde_json::from_str(&std::fs::read_to_string(out_file("tokens.json")).unwrap()).unwrap();
    let (api, rdv) = (
        t["api"].as_str().unwrap().to_owned(),
        t["rdv"].as_str().unwrap().to_owned(),
    );
    let (s, _) = bearer("POST", "/api/logout", &api).await;
    let (s2, _) = bearer("POST", "/api/currentUser", &api).await;
    c.check(
        "d.logout_api",
        s == 200 && s2 == 401,
        format!("logout(api)={s}; api afterwards={s2}"),
    );
    let _ = rdv;
}

/// The real heartbeat loop (`sync::start`), carrying pending intents only (no
/// `/api/fast/bind` call, as when the IPC hand-over to `--server` failed).
async fn phase_sync(c: &mut Checks) {
    set_server(&env("INTEROP_SERVER_KEY"));
    let (_api, _rdv) = login(c, "sync").await;
    let p = begin_bind("bind");
    crate::hbbs_http::sync::start();
    let acked = |seq: u64| {
        let (a, s, _) = heartbeat_bind_fields();
        a.is_none() && s >= seq
    };
    let mut ok = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if acked(p.seq) {
            ok = true;
            break;
        }
    }
    c.check(
        "c.sync_loop_bind_acked",
        ok,
        format!(
            "pending bind seq {} acknowledged via sync loop heartbeat",
            p.seq
        ),
    );
    std::fs::write(
        out_file("sync_bind.json"),
        json!({"seq": p.seq}).to_string(),
    )
    .unwrap();
    // Wait for the driver to check the DB (bound), then unbind the same way.
    let go = out_file("sync_go_unbind");
    for _ in 0..120 {
        if go.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    LocalConfig::set_option("access_token".to_owned(), String::new());
    LocalConfig::set_option(
        crate::hbbs_http::fast_auth::OPT_RDV_TOKEN.to_owned(),
        String::new(),
    );
    let u = begin_bind("unbind");
    let mut ok = false;
    // Heartbeats without connections go every 15 s.
    for _ in 0..80 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if acked(u.seq) {
            ok = true;
            break;
        }
    }
    c.check(
        "c.sync_loop_unbind_acked",
        ok,
        format!(
            "pending unbind seq {} acknowledged via sync loop heartbeat",
            u.seq
        ),
    );
    std::fs::write(
        out_file("sync_unbind.json"),
        json!({"seq": u.seq}).to_string(),
    )
    .unwrap();
}

/// Server presents a certificate from another CA: everything fails, nothing
/// falls back to plain HTTP or to accepting the certificate.
async fn phase_strict(c: &mut Checks) {
    set_server(&env("INTEROP_SERVER_KEY"));
    let base = base_url();
    c.check("e.base_https", base.starts_with("https://"), base.clone());
    let caps = caps_for(&base).await;
    c.check(
        "e.caps_untrusted_ca",
        caps.is_none(),
        format!("caps={caps:?}"),
    );
    let ans = crate::hbbs_http::fast_auth::login_sealed(login_req()).await;
    c.check(
        "e.login_untrusted_ca",
        ans.contains("error") && !ans.contains("access_token"),
        ans.clone(),
    );
    let r = post_signed(&format!("{base}/api/heartbeat"), "{}".to_owned()).await;
    c.check(
        "e.post_signed_untrusted_ca",
        r.is_err(),
        format!(
            "{:?}",
            r.as_ref().map(|x| x.status).map_err(|e| format!("{e:?}"))
        ),
    );
    // A plain URL never gets a client that would talk to the https base.
    let plain = format!(
        "http://{}/api/heartbeat",
        crate::increase_port(&env("INTEROP_RENDEZVOUS"), -2)
    );
    c.check(
        "e.derived_never_plain",
        !base_url().starts_with("http://")
            && crate::ui_interface::get_api_server().starts_with("https://"),
        format!("derived={} (plain port {plain} unused)", base_url()),
    );
}

#[test]
#[ignore]
fn interop_18() {
    isolate();
    let phase = env("INTEROP_PHASE");
    let mut c = Checks { failed: vec![] };
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        match phase.as_str() {
            "reg" => phase_reg(&mut c).await,
            "main" => phase_main(&mut c).await,
            "bearer" => phase_bearer(&mut c).await,
            "bearer2" => phase_bearer2(&mut c).await,
            "sync" => phase_sync(&mut c).await,
            "strict" => phase_strict(&mut c).await,
            "login" => {
                set_server(&env("INTEROP_SERVER_KEY"));
                login(&mut c, "login").await;
            }
            // D19 step 2, over the real signalling port. The driver starts the
            // server with FAST_LISTPEERS_TOKEN=Y FAST_RDV_RAW=N.
            "proof" => {
                use crate::hbbs_http::fast_auth::OPT_RDV_PROOF;
                set_server(&env("INTEROP_SERVER_KEY"));
                login(&mut c, "proof").await;
                // The server answers loopback connections on P-1 as admin
                // console commands, so ListPeers must come from a real address:
                // rendezvous on the LAN address, the API kept on the cert's name.
                if let Ok(lan) = std::env::var("INTEROP_RENDEZVOUS_LAN") {
                    let api = format!("https://{}", env("INTEROP_RENDEZVOUS").replace("52216", "52220"));
                    Config::set_option("api-server".to_owned(), api);
                    Config::set_option("custom-rendezvous-server".to_owned(), lan);
                    crate::ui_interface::refresh_options();
                }
                let list = || crate::client::peer_online::list_server_peers(Duration::from_secs(5));
                LocalConfig::set_option(OPT_RDV_PROOF.to_owned(), "p1".to_owned());
                let r = list().await;
                c.check(
                    "proof.list_with_proof",
                    r.is_ok(),
                    format!("{:?}", r.as_ref().map(|v| v.len()).map_err(|e| e.to_string())),
                );
                let r = list().await;
                c.check("proof.second_call_fresh_proof", r.is_ok(), "a new proof per request");
                LocalConfig::set_option(OPT_RDV_PROOF.to_owned(), "".to_owned());
                let r = list().await;
                c.check(
                    "proof.raw_refused_when_rdv_raw_n",
                    matches!(&r, Err(e) if e.to_string() == "login_required"),
                    format!("{:?}", r.map(|v| v.len()).map_err(|e| e.to_string())),
                );
                // Caps carry p1, and the probe turns proofs on by itself.
                forget_caps();
                let base = base_url();
                let caps = caps_for(&base).await;
                c.check(
                    "proof.caps_p1_sets_flag",
                    caps.map(|x| x.features.iter().any(|f| f == "p1")).unwrap_or(false)
                        && LocalConfig::get_option(OPT_RDV_PROOF) == "p1",
                    format!("flag={}", LocalConfig::get_option(OPT_RDV_PROOF)),
                );
            }
            p => panic!("unknown phase {p}"),
        }
    });
    println!(
        "INTEROP phase {phase}: {} failed {:?}",
        c.failed.len(),
        c.failed
    );
    assert!(c.failed.is_empty(), "failed: {:?}", c.failed);
}
