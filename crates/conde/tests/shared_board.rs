//! The shared board's v2 server half (DESIGN-v2.md §6, §9, §11): migration of a v1 host,
//! mailboxes with route generations, the routes push, the admission window, the refusals for
//! a migrated host, non-disclosure and target-free listings. Every case runs the real server
//! (`conde::cloud::start`) over HTTP and raw bridge WebSockets, on SQLite and, with
//! CONDE_TEST_PG, on Postgres.

#![allow(dead_code)]

#[path = "pg/mod.rs"]
mod pg;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use conde::dispatch::Dispatcher;
use conde_remote::{ServerConfig, ServerHandle};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

const WAIT: Duration = Duration::from_secs(5);

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

async fn board(on_pg: bool) -> Option<Arc<Dispatcher>> {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let url = if on_pg {
        match blocking(pg::fresh_database).await {
            Some(url) => Some(url),
            None => {
                pg::skip("the shared board suite on Postgres");
                return None;
            }
        }
    } else {
        None
    };
    Some(Arc::new(
        blocking(move || match url {
            Some(url) => Dispatcher::connect(&url, conde::store::postgres::PgOpen::SERVER).unwrap(),
            None => Dispatcher::open_in_memory().unwrap(),
        })
        .await,
    ))
}

fn run<F: std::future::Future<Output = ()>>(on_pg: bool, case: impl FnOnce(Arc<Dispatcher>) -> F) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let Some(d) = rt.block_on(board(on_pg)) else {
        return;
    };
    rt.block_on(case(d.clone()));
    drop(rt);
    drop(d);
}

macro_rules! on_both {
    ($($case:ident),* $(,)?) => {
        mod sqlite {
            $(#[test]
            fn $case() {
                super::run(false, super::$case);
            })*
        }
        mod postgres {
            $(#[test]
            fn $case() {
                super::run(true, super::$case);
            })*
        }
    };
}

on_both!(
    g8_the_preview_finds_candidates_in_message_relationships,
    g8_migration_publishes_the_list_fences_v1_and_replays_its_manifest,
    g8_a_v1_host_keeps_exchanging_messages_with_a_migrated_one,
    g5_an_unpublished_name_reads_like_one_that_never_existed,
    g15_unpublish_republish_and_takeover_move_the_route_generation,
    an_outcome_at_a_moved_generation_reattempts_at_the_current_route,
    a_late_delivered_at_a_moved_generation_reattempts_at_the_current_route,
    g11_the_window_bounds_claims_while_acks_and_routes_flow,
    a_migrated_host_refuses_session_addresses_and_v1_bridges,
    min_proto_2_refuses_every_v1_hello,
    listings_show_kind_and_host_never_a_target,
    a_mailbox_row_is_reached_only_when_delivered,
    board_info_names_the_board_account_and_host,
    publishing_joins_the_welcomes_lobby,
    a_newer_kind_is_kept,
    a_refused_publish_leaves_the_kind_as_it_was,
    a_notice_reaches_the_reachable_public_agent,
    a_notice_pages_the_human_when_the_agent_is_not_reachable,
    a_live_vm_agent_is_no_longer_the_public_agent,
    a_published_mailbox_is_renamed_in_place,
    a_mailbox_rename_is_refused_for_what_it_may_not_rename,
    a_renamed_mailbox_is_taken_over_and_unpublished_as_itself,
    service_notify_refuses_a_bad_person_text_or_link,
    the_same_event_id_is_answered_once_without_a_second_message,
    a_notice_pages_the_human_when_the_claude_sign_in_is_known_expired,
    the_startup_probe_is_sent_once_on_the_first_live_endpoint_and_the_reply_marks_ready,
    a_service_reads_a_persons_presence_and_nothing_else,
    presence_always_carries_the_principal_key,
    the_relay_ops_take_no_bearer_key_a_services_included,
    a_service_reads_the_sign_in_its_machine_reported,
    a_signed_in_report_clears_an_expired_sign_in_and_the_person_is_reachable_again,
    a_held_mailbox_attempt_is_abandoned_when_the_mailbox_leaves_the_endpoints,
    a_hold_reported_after_its_mailbox_left_is_abandoned,
    a_mailbox_without_a_live_session_gets_no_attempt_until_it_is_back,
    failed_attempts_of_an_earlier_version_are_removed_at_the_start,
    a_hold_reported_after_its_mailbox_came_back_is_kept,
    the_route_revision_orders_snapshots_and_answers,
    a_takeover_abandons_only_open_attempts,
    a_read_hold_is_kept_when_the_mailbox_leaves_the_endpoints,
    a_late_outcome_at_a_moved_generation_keeps_a_read_notification_read,
    an_agent_machine_publishes_only_its_public_agent,
    an_agent_machine_registers_pins_and_migrates_only_its_public_agent,
);

// --- harness -----------------------------------------------------------------------------------

struct Srv {
    d: Arc<Dispatcher>,
    server: ServerHandle,
    addr: SocketAddr,
    http: reqwest::Client,
}

fn config() -> ServerConfig {
    ServerConfig {
        poll_interval: Duration::from_millis(50),
        ..ServerConfig::default()
    }
}

async fn srv(d: &Arc<Dispatcher>, config: ServerConfig) -> Srv {
    let server = conde::cloud::start(d.clone(), "127.0.0.1:0".parse().unwrap(), config)
        .await
        .unwrap();
    let addr = server.local_addr();
    Srv {
        d: d.clone(),
        server,
        addr,
        http: reqwest::Client::new(),
    }
}

/// A host credential: (user, host, key).
#[derive(Clone)]
struct Key {
    user: String,
    host: String,
    key: String,
}

impl Srv {
    async fn key(&self, user: &str, host: &str) -> Key {
        let key = format!("conde_test_{}", conde::util::new_ulid());
        let digest = conde_remote::token_digest(&key);
        let (d, u, h) = (self.d.clone(), user.to_string(), host.to_string());
        blocking(move || {
            d.with_tx(|tx| {
                conde::ops::hosts::insert_key(
                    tx,
                    &u,
                    &h,
                    &digest,
                    "test",
                    "2026-10-09T00:00:00.000Z",
                )
            })
            .unwrap()
        })
        .await;
        Key {
            user: user.into(),
            host: host.into(),
            key,
        }
    }

    /// One `/v1/rpc` request; the whole response object.
    async fn rpc(
        &self,
        k: &Key,
        actor: Option<&str>,
        op: &str,
        body: Value,
        idem: Option<&str>,
    ) -> Value {
        let mut req = json!({"v": 1, "type": "request", "request_id": conde::util::new_ulid(), "op": op, "body": body});
        if let Some(a) = actor {
            req["actor"] = json!(a);
        }
        if let Some(i) = idem {
            req["idempotency_key"] = json!(i);
        }
        self.http
            .post(format!("http://{}/v1/rpc", self.addr))
            .bearer_auth(&k.key)
            .json(&req)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// A mutation or query that must succeed; mutations get a fresh idempotency key.
    async fn ok(&self, k: &Key, actor: Option<&str>, op: &str, body: Value) -> Value {
        let r = self
            .rpc(k, actor, op, body.clone(), Some(&conde::util::new_ulid()))
            .await;
        assert_eq!(r["ok"], true, "{op} {body} as {actor:?}@{}: {r}", k.host);
        r["result"].clone()
    }

    /// A request that must fail: (code, message).
    async fn err(&self, k: &Key, actor: Option<&str>, op: &str, body: Value) -> (String, String) {
        let r = self
            .rpc(k, actor, op, body.clone(), Some(&conde::util::new_ulid()))
            .await;
        assert_eq!(
            r["ok"], false,
            "{op} {body} as {actor:?}@{} should fail: {r}",
            k.host
        );
        (
            r["error"]["code"].as_str().unwrap().into(),
            r["error"]["message"].as_str().unwrap().into(),
        )
    }

    async fn send(&self, k: &Key, actor: &str, to: &str, text: &str) -> String {
        let r = self
            .ok(
                k,
                Some(actor),
                "message.send",
                json!({"to": {"agent": to}, "text": text}),
            )
            .await;
        r["message_id"].as_str().unwrap().to_string()
    }

    async fn ws(&self, k: &Key) -> Ws {
        let mut req = format!("ws://{}/v1/bridge", self.addr)
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            "authorization",
            format!("Bearer {}", k.key).parse().unwrap(),
        );
        let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        Ws {
            ws,
            buffer: VecDeque::new(),
            closed: false,
        }
    }

    /// A v1 bridge of `k`'s host, fenced in, with harness endpoints.
    async fn v1(&self, k: &Key, instance: &str, endpoints: Value) -> Ws {
        let mut ws = self.ws(k).await;
        ws.send(json!({"v": 1, "type": "hello", "host_id": k.host, "bridge_instance": instance, "endpoints": endpoints}))
            .await;
        ws.wait_fenced_in(&self.d, instance).await;
        ws
    }

    /// A v2 bridge of `k`'s host with its window and mailbox endpoints, fenced in.
    async fn v2(&self, k: &Key, instance: &str, window: u32, mailboxes: &[&str]) -> Ws {
        let mut ws = self.ws(k).await;
        let endpoints: Vec<Value> = mailboxes
            .iter()
            .map(|m| json!({"kind": "mailbox", "mailbox_id": m}))
            .collect();
        ws.send(
            json!({"v": 1, "type": "hello", "host_id": k.host, "bridge_instance": instance,
                       "endpoints": endpoints, "proto": 2, "window": window}),
        )
        .await;
        ws.wait_fenced_in(&self.d, instance).await;
        ws
    }

    async fn attempts(&self) -> Vec<conde::store::AttemptRow> {
        let d = self.d.clone();
        blocking(move || d.with_conn(|t| t.attempts()).unwrap()).await
    }

    async fn agent(&self, owner: &str, name: &str) -> conde::store::Agent {
        let (d, owner, name) = (self.d.clone(), owner.to_string(), name.to_string());
        blocking(move || {
            d.with_conn(|t| {
                let uid = t.user_id(&owner)?.unwrap();
                t.agent_by_name(uid, &name)
            })
            .unwrap()
            .unwrap()
        })
        .await
    }

    async fn migrate(&self, k: &Key, publish: &[&str], idem: &str) -> Value {
        let r = self
            .rpc(
                k,
                None,
                "host.migrate_v2",
                json!({"publish": publish}),
                Some(idem),
            )
            .await;
        assert_eq!(r["ok"], true, "{r}");
        r["result"].clone()
    }
}

struct Ws {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    buffer: VecDeque<Value>,
    closed: bool,
}

impl Ws {
    async fn send(&mut self, v: Value) {
        self.ws
            .send(tungstenite::Message::text(v.to_string()))
            .await
            .unwrap();
    }

    /// The next text frame within `limit`; None on timeout or close.
    async fn read(&mut self, limit: Duration) -> Option<Value> {
        if self.closed {
            return None;
        }
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            match tokio::time::timeout_at(deadline, self.ws.next()).await {
                Err(_) => return None,
                Ok(Some(Ok(tungstenite::Message::Text(t)))) => {
                    return Some(serde_json::from_str(&t).unwrap());
                }
                Ok(Some(Ok(tungstenite::Message::Close(_)) | Err(_)) | None) => {
                    self.closed = true;
                    return None;
                }
                Ok(Some(Ok(_))) => continue,
            }
        }
    }

    /// The next frame of `kind`, keeping frames of other kinds for later.
    async fn next(&mut self, kind: &str) -> Value {
        if let Some(i) = self.buffer.iter().position(|f| f["type"] == kind) {
            return self.buffer.remove(i).unwrap();
        }
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let f = self
                .read(left)
                .await
                .unwrap_or_else(|| panic!("no {kind} frame (buffered: {:?})", self.buffer));
            if f["type"] == kind {
                return f;
            }
            self.buffer.push_back(f);
        }
    }

    /// No frame of `kind` arrives within `quiet`.
    async fn none(&mut self, kind: &str, quiet: Duration) {
        assert!(
            !self.buffer.iter().any(|f| f["type"] == kind),
            "unexpected {kind}: {:?}",
            self.buffer
        );
        let deadline = tokio::time::Instant::now() + quiet;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return;
            }
            match self.read(left).await {
                None => return,
                Some(f) if f["type"] == kind => panic!("unexpected {kind}: {f}"),
                Some(f) => self.buffer.push_back(f),
            }
        }
    }

    /// The connection's error frame and its close.
    async fn refused(&mut self) -> Value {
        let err = self.next("error").await;
        assert_eq!(self.read(WAIT).await, None, "closed after the error");
        err
    }

    async fn outcome(
        &mut self,
        attempt: &str,
        seq: u64,
        status: &str,
        reason: Option<&str>,
    ) -> Value {
        self.send(json!({"v": 1, "type": "outcome", "attempt_id": attempt, "event_seq": seq, "status": status,
                         "reason": reason}))
            .await;
        let ack = self.next("outcome_ack").await;
        assert_eq!(ack["attempt_id"], attempt, "{ack}");
        ack
    }

    async fn wait_fenced_in(&mut self, d: &Arc<Dispatcher>, instance: &str) {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let (d, i) = (d.clone(), instance.to_string());
            let state = blocking(move || d.with_conn(|t| t.bridge_instance(&i)).unwrap()).await;
            if state.is_some_and(|(_, s)| s == "active") {
                return;
            }
            if let Some(f) = self.buffer.iter().find(|f| f["type"] == "error") {
                panic!("hello of {instance} refused: {f}");
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{instance} never fenced in"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn eventually<F: std::future::Future<Output = bool>>(
    what: &str,
    mut check: impl FnMut() -> F,
) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !check().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl Ws {
    /// The notify of `message_id`; notifies of other messages on the way are delivered.
    async fn notify_for(&mut self, message_id: &str) -> Value {
        loop {
            let n = self.next("notify").await;
            if n["message_id"] == message_id {
                return n;
            }
            self.outcome(n["attempt_id"].as_str().unwrap(), 1, "delivered", None)
                .await;
        }
    }
}

// --- the fixture: kdobmayer's v1 host homepc, ben's v1 host benbox ------------------------------

const DESK: &str = "claude:s-desk-5f2c";
const WORKER: &str = "codex:t-worker-91aa";
const LONELY: &str = "claude:s-lonely-77d0";
const KD: &str = "human:kd";
const RELAY: &str = "codex:t-relay-3b1e";

struct Fx {
    s: Srv,
    kd: Key,
    ben: Key,
}

/// homepc (kd): desk (Claude, pinned by the human), worker (Codex), lonely (Claude); kd's human
/// name kd/human is the board's own (bound to the web host). benbox (ben): relay (Codex). desk and relay exchange DMs and both are in #dev, where desk posts; one desk
/// post in #dev is an imported row (no notification, dated before a notified message).
async fn fixture(d: &Arc<Dispatcher>, config: ServerConfig) -> Fx {
    let s = srv(d, config).await;
    let kd = s.key("kd", "homepc").await;
    let ben = s.key("ben", "benbox").await;
    s.ok(&kd, Some(DESK), "agent.register", json!({"name": "desk"}))
        .await;
    s.ok(
        &kd,
        Some(WORKER),
        "agent.register",
        json!({"name": "worker"}),
    )
    .await;
    s.ok(
        &kd,
        Some(LONELY),
        "agent.register",
        json!({"name": "lonely"}),
    )
    .await;
    s.ok(
        &kd,
        Some(KD),
        "agent.pin",
        json!({"name": "desk", "address": DESK}),
    )
    .await;
    s.ok(
        &ben,
        Some(RELAY),
        "agent.register",
        json!({"name": "relay"}),
    )
    .await;
    s.send(&ben, RELAY, "kd/desk", "hi desk").await;
    s.send(&kd, DESK, "ben/relay", "hi relay").await;
    s.send(&kd, WORKER, "lonely", "same owner only").await;
    s.ok(
        &kd,
        Some(DESK),
        "channel.create",
        json!({"channel": "#dev"}),
    )
    .await;
    s.ok(
        &ben,
        Some(RELAY),
        "channel.join",
        json!({"channel": "#dev"}),
    )
    .await;
    s.ok(
        &kd,
        Some(DESK),
        "message.send",
        json!({"to": {"channel": "#dev"}, "text": "a post"}),
    )
    .await;
    // An imported post: what `conde import` writes (kond's old date, no notification).
    let desk = s.agent("kd", "desk").await;
    let d2 = d.clone();
    blocking(move || {
        d2.with_tx(|tx| {
            let dev = tx.channel_by_name("dev")?.unwrap();
            tx.insert_message(&conde::store::NewMessage {
                id: &conde::util::new_ulid(),
                sender_id: &desk.id,
                recipient_id: None,
                channel_id: Some(&dev.id),
                text: "from kond",
                reply_to: None,
                created_at: "2026-08-01T00:00:00.000Z",
            })?;
            Ok(())
        })
        .unwrap()
    })
    .await;
    Fx { s, kd, ben }
}

/// The agent id of `kd/<name>`.
async fn id(s: &Srv, name: &str) -> String {
    s.agent("kd", name).await.id
}

/// homepc migrated with `publish` (names), connected as a v2 bridge with `window`.
async fn migrated(fx: &Fx, publish: &[&str], window: u32) -> (Ws, Vec<String>) {
    let mut ids = Vec::new();
    for n in publish {
        ids.push(id(&fx.s, n).await);
    }
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    fx.s.migrate(&fx.kd, &refs, &conde::util::new_ulid()).await;
    let ws =
        fx.s.v2(
            &fx.kd,
            &format!("v2-{}", conde::util::new_ulid()),
            window,
            &refs,
        )
        .await;
    (ws, ids)
}

fn mailbox(id: &str) -> String {
    format!("mailbox:{id}@homepc")
}

fn routes_of(frame: &Value) -> Vec<(String, u64)> {
    let mut r: Vec<(String, u64)> = frame["mailboxes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["mailbox_id"].as_str().unwrap().to_string(),
                m["route_generation"].as_u64().unwrap(),
            )
        })
        .collect();
    r.sort();
    r
}

// --- G8 ---------------------------------------------------------------------------------------

async fn g8_the_preview_finds_candidates_in_message_relationships(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let p =
        fx.s.ok(&fx.kd, None, "host.migrate_preview", json!({}))
            .await;
    let preview: conde::protocol::v2::MigratePreview = serde_json::from_value(p.clone()).unwrap();
    let names: Vec<&str> = preview.rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        ["desk", "lonely", "worker"],
        "every bound row of this host, nothing of benbox nor the web host"
    );
    let row = |n: &str| preview.rows.iter().find(|r| r.name == n).unwrap().clone();
    let desk = row("desk");
    assert!(desk.candidate);
    assert_eq!(
        (desk.address.as_str(), desk.pin.as_deref()),
        (&*format!("{DESK}@homepc"), Some(&*format!("{DESK}@homepc")))
    );
    let ev: Vec<(String, String, String, u64)> = desk
        .evidence
        .iter()
        .map(|e| {
            let j = serde_json::to_value(e).unwrap();
            (
                j["via"].as_str().unwrap().into(),
                e.with.clone(),
                j["source"].as_str().unwrap().into(),
                e.messages,
            )
        })
        .collect();
    assert_eq!(
        ev,
        [
            ("channel".into(), "#dev".into(), "imported".into(), 1),
            ("channel".into(), "#dev".into(), "later".into(), 1),
            ("dm".into(), "ben/relay".into(), "later".into(), 2),
        ],
        "{p}"
    );
    assert!(desk.evidence.iter().all(|e| !e.last_at.is_empty()));
    for n in ["lonely", "worker"] {
        let r = row(n);
        assert!(
            !r.candidate && r.evidence.is_empty(),
            "a same-owner DM is no evidence: {r:?}"
        );
    }
    // Read-only: nothing changed, and ben's host sees only its own row.
    assert_eq!(
        fx.s.agent("kd", "desk").await.address.unwrap().to_string(),
        format!("{DESK}@homepc")
    );
    let theirs =
        fx.s.ok(&fx.ben, None, "host.migrate_preview", json!({}))
            .await;
    assert_eq!(theirs["rows"].as_array().unwrap().len(), 1, "{theirs}");
    assert_eq!(
        theirs["rows"][0]["candidate"], true,
        "relay has DMs with kd/desk and posts nowhere: {theirs}"
    );
}

async fn g8_migration_publishes_the_list_fences_v1_and_replays_its_manifest(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let mut old = s
        .v1(
            &fx.kd,
            "v1-homepc",
            json!([{"kind": "claude", "session_id": "s-desk-5f2c"}]),
        )
        .await;
    eventually("the v1 bridge's session recorded", || {
        let d = d.clone();
        async move {
            blocking(move || d.with_conn(|t| t.endpoint_rows()).unwrap())
                .await
                .iter()
                .any(|e| e.host == "homepc")
        }
    })
    .await;
    let desk = id(s, "desk").await;
    let before = s.agent("kd", "desk").await.binding_version;
    let key = conde::util::new_ulid();
    let manifest = s.migrate(&fx.kd, &[&desk], &key).await;

    // The connected v1 bridge of the host is fenced and closed.
    assert_eq!(old.refused().await["code"], "fenced");
    // Exactly the confirmed list is published; the other names are unbound.
    let m: conde::protocol::v2::Manifest = serde_json::from_value(manifest.clone()).unwrap();
    let rows: Vec<(&str, &str, Option<&str>, bool)> = m
        .bindings
        .iter()
        .map(|b| {
            (
                b.name.as_str(),
                b.address.as_str(),
                b.pin.as_deref(),
                b.published.is_some(),
            )
        })
        .collect();
    let (desk_at, worker_at, lonely_at) = (
        format!("{DESK}@homepc"),
        format!("{WORKER}@homepc"),
        format!("{LONELY}@homepc"),
    );
    assert_eq!(
        rows,
        [
            ("desk", desk_at.as_str(), Some(desk_at.as_str()), true),
            ("lonely", lonely_at.as_str(), None, false),
            ("worker", worker_at.as_str(), None, false),
        ]
    );
    let desk_row = s.agent("kd", "desk").await;
    assert_eq!(desk_row.address.unwrap().to_string(), mailbox(&desk));
    assert_eq!(
        (desk_row.binding_version, desk_row.pinned),
        (before + 1, None),
        "a new generation, no pin"
    );
    let route = m.bindings[0].published.clone().unwrap();
    assert_eq!(
        (route.mailbox_id.as_str(), route.route_generation as i64),
        (desk.as_str(), before + 1)
    );
    assert_eq!(
        s.agent("kd", "human").await.address.unwrap().to_string(),
        "human:kd@web",
        "the human name is not the host's"
    );
    assert!(
        s.agent("kd", "lonely").await.address.is_none()
            && s.agent("kd", "worker").await.address.is_none()
    );
    // No harness address and no endpoint row left for the host, and the host is mailbox-only.
    let (agents, endpoints) = blocking({
        let d = d.clone();
        move || {
            d.with_conn(|t| {
                Ok((
                    t.owner_agents(t.user_id("kd")?.unwrap())?,
                    t.endpoint_rows()?,
                ))
            })
            .unwrap()
        }
    })
    .await;
    let mailbox_only = s.ok(&fx.kd, None, "board.info", json!({})).await["mailbox_only"] == true;
    for a in &agents {
        let harness = |s: &str| s.starts_with("claude:") || s.starts_with("codex:");
        assert!(
            !a.address.as_ref().is_some_and(|x| harness(&x.to_string())),
            "{a:?}"
        );
        assert!(
            !a.pinned.as_deref().is_some_and(|p| p.ends_with("@homepc")),
            "{a:?}"
        );
    }
    assert!(
        !endpoints.iter().any(|e| e.host == "homepc"),
        "{endpoints:?}"
    );
    assert!(mailbox_only);

    // The stored answer replays identically under the same key (after a kill before the local apply).
    let replay = s.migrate(&fx.kd, &[&desk], &key).await;
    assert_eq!(replay, manifest);
    // A new key on a migrated host is refused, and changes nothing.
    let r = s
        .rpc(
            &fx.kd,
            None,
            "host.migrate_v2",
            json!({"publish": []}),
            Some("another"),
        )
        .await;
    assert_eq!(r["error"]["code"], "conflict", "{r}");
    assert_eq!(
        s.agent("kd", "desk").await.address.unwrap().to_string(),
        mailbox(&desk)
    );
    // A name that is not bound on the host is refused before anything changes.
    let ben_relay = s.agent("ben", "relay").await.id;
    let r = s
        .rpc(
            &fx.ben,
            None,
            "host.migrate_v2",
            json!({"publish": [desk]}),
            Some("k1"),
        )
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    assert!(
        s.agent("ben", "relay").await.address.is_some(),
        "{ben_relay} untouched"
    );
}

async fn g8_a_v1_host_keeps_exchanging_messages_with_a_migrated_one(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let mut ben = s
        .v1(
            &fx.ben,
            "v1-benbox",
            json!([{"kind": "codex", "thread_id": "t-relay-3b1e"}]),
        )
        .await;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = &ids[0];
    let generation = s.agent("kd", "desk").await.binding_version as u64;
    assert_eq!(
        routes_of(&home.next("routes").await),
        [(desk.clone(), generation)],
        "routes on connect"
    );
    // The re-attempted DM from before the migration arrives at the mailbox, then a new one.
    let first = home.next("notify").await;
    home.outcome(first["attempt_id"].as_str().unwrap(), 1, "delivered", None)
        .await;
    let id = s.send(&fx.ben, RELAY, "kd/desk", "still there?").await;
    let n = home.notify_for(&id).await;
    assert_eq!(
        n["endpoint"],
        json!({"kind": "mailbox", "mailbox_id": desk})
    );
    assert_eq!(n["binding_version"].as_u64(), Some(generation));
    assert_eq!(n["text"], "", "a v2 notify carries no text");
    assert_eq!(
        (
            n["kind"].clone(),
            n["sender"].clone(),
            n["place"].clone(),
            n["member"].clone()
        ),
        (json!("dm"), json!("ben/relay"), json!("dm"), json!(true))
    );
    assert!(n["badges"].is_array(), "{n}");
    home.outcome(n["attempt_id"].as_str().unwrap(), 1, "delivered", None)
        .await;
    // The mailbox answers as itself; the v1 host gets a v1 notify with its text.
    let reply = s.send(&fx.kd, &mailbox(desk), "ben/relay", "yes").await;
    let back = ben.notify_for(&reply).await;
    assert_eq!(
        back["endpoint"],
        json!({"kind": "codex", "thread_id": "t-relay-3b1e"})
    );
    assert!(
        back["text"]
            .as_str()
            .unwrap()
            .contains(&format!("from kd/desk. Read it with: conde read {reply}"))
    );
    assert!(
        back.get("kind").is_none(),
        "no structured fields on v1: {back}"
    );
    ben.outcome(back["attempt_id"].as_str().unwrap(), 1, "delivered", None)
        .await;
    let read = s
        .ok(&fx.ben, Some(RELAY), "message.read", json!({"id": reply}))
        .await;
    assert_eq!(read["messages"][0]["from"], "kd/desk", "{read}");
    // A channel post with a mention reaches the mailbox with the place and membership.
    s.ok(
        &fx.ben,
        Some(RELAY),
        "message.send",
        json!({"to": {"channel": "#dev"}, "text": "@kd/desk look"}),
    )
    .await;
    let m = home.next("notify").await;
    assert_eq!(
        (m["kind"].clone(), m["place"].clone(), m["member"].clone()),
        (json!("mention"), json!("#dev"), json!(true))
    );
}

// --- G5 ---------------------------------------------------------------------------------------

async fn g5_an_unpublished_name_reads_like_one_that_never_existed(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (mut home, _) = migrated(&fx, &["desk"], 8).await;
    home.next("routes").await;
    let queued_for_lonely = || {
        let d = d.clone();
        blocking(move || {
            d.with_conn(|t| t.notifications())
                .unwrap()
                .iter()
                .filter(|n| n.recipient_name == "kd/lonely")
                .count()
        })
    };
    let before = queued_for_lonely().await;
    // lonely was registered and is now unpublished; ghost never existed.
    for (op, body) in [
        (
            "message.send",
            json!({"to": {"agent": "kd/NAME"}, "text": "hello?"}),
        ),
        ("agent.resolve", json!({"name": "kd/NAME"})),
        (
            "channel.invite",
            json!({"channel": "#dev", "name": "kd/NAME"}),
        ),
    ] {
        let ask =
            |n: &str| serde_json::from_str::<Value>(&body.to_string().replace("NAME", n)).unwrap();
        let lonely = s.err(&fx.ben, Some(RELAY), op, ask("lonely")).await;
        let ghost = s.err(&fx.ben, Some(RELAY), op, ask("ghost")).await;
        assert_eq!(
            lonely,
            (
                "not_found".into(),
                "recipient unavailable: kd/lonely".into()
            ),
            "{op}"
        );
        assert_eq!(
            ghost,
            ("not_found".into(), "recipient unavailable: kd/ghost".into()),
            "{op}"
        );
    }
    let lonely = s
        .err(
            &fx.ben,
            Some(RELAY),
            "profile.get",
            json!({"name": "kd/lonely"}),
        )
        .await;
    let ghost = s
        .err(
            &fx.ben,
            Some(RELAY),
            "profile.get",
            json!({"name": "kd/ghost"}),
        )
        .await;
    assert_eq!(
        (lonely.0, lonely.1.replace("lonely", "X")),
        (ghost.0, ghost.1.replace("ghost", "X"))
    );
    // Nothing was queued for the unpublished name, and nothing reaches the host for it.
    assert_eq!(queued_for_lonely().await, before);
    let desk_first = home.next("notify").await; // the DM from before the migration, at the mailbox
    assert_eq!(desk_first["recipient"], "kd/desk");
    home.none("notify", Duration::from_millis(300)).await;
}

// --- G15 --------------------------------------------------------------------------------------

async fn g15_unpublish_republish_and_takeover_move_the_route_generation(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    let g1 = s.agent("kd", "desk").await.binding_version as u64;
    assert_eq!(routes_of(&home.next("routes").await), [(desk.clone(), g1)]);
    let pre = home.next("notify").await; // the DM from before the migration
    home.outcome(pre["attempt_id"].as_str().unwrap(), 1, "delivered", None)
        .await;

    // Unpublish at the current generation: the route is gone, a remote send is refused.
    let u = s
        .ok(
            &fx.kd,
            None,
            "mailbox.unpublish",
            json!({"mailbox_id": desk, "expected_generation": g1}),
        )
        .await;
    assert_eq!(
        unrevised(u),
        json!({"mailbox_id": desk, "route_generation": g1 + 1})
    );
    assert_eq!(routes_of(&home.next("routes").await), []);
    let refused = s
        .err(
            &fx.ben,
            Some(RELAY),
            "message.send",
            json!({"to": {"agent": "kd/desk"}, "text": "x"}),
        )
        .await;
    assert_eq!(
        refused,
        ("not_found".into(), "recipient unavailable: kd/desk".into())
    );
    home.none("notify", Duration::from_millis(300)).await;
    // A stale unpublish conflicts.
    let (code, _) = s
        .err(
            &fx.kd,
            None,
            "mailbox.unpublish",
            json!({"mailbox_id": desk, "expected_generation": g1}),
        )
        .await;
    assert_eq!(code, "conflict");

    // Re-publishing the same name: the same mailbox at a new generation; messages flow again.
    let p = s
        .ok(&fx.kd, None, "mailbox.publish", json!({"name": "desk"}))
        .await;
    let g3 = g1 + 2;
    assert_eq!(
        unrevised(p.clone()),
        json!({"name": "desk", "mailbox_id": desk, "route_generation": g3})
    );
    assert_eq!(
        s.ok(&fx.kd, None, "mailbox.publish", json!({"name": "desk"}))
            .await,
        p,
        "again: a no-op"
    );
    assert_eq!(routes_of(&home.next("routes").await), [(desk.clone(), g3)]);
    let mine = s.ok(&fx.kd, None, "mailbox.mine", json!({})).await;
    assert_eq!(
        unrevised(mine),
        json!({"mailboxes": [{"name": "desk", "mailbox_id": desk, "route_generation": g3}]})
    );
    let id = s.send(&fx.ben, RELAY, "kd/desk", "back?").await;
    let n = home.next("notify").await;
    assert_eq!(
        (n["message_id"].as_str(), n["binding_version"].as_u64()),
        (Some(id.as_str()), Some(g3))
    );
    // Left without an outcome: the takeover must re-attempt it at the new host.

    // Another host of the same owner takes the name over.
    let laptop = s.key("kd", "laptop").await;
    s.migrate(&laptop, &[], &conde::util::new_ulid()).await;
    let (code, _) = s
        .err(&laptop, None, "mailbox.publish", json!({"name": "desk"}))
        .await;
    assert_eq!(code, "conflict", "published on homepc: --take is needed");
    let t = s
        .ok(
            &laptop,
            None,
            "mailbox.publish",
            json!({"name": "desk", "take": true}),
        )
        .await;
    let g4 = g3 + 1;
    assert_eq!(
        unrevised(t),
        json!({"name": "desk", "mailbox_id": desk, "route_generation": g4})
    );
    // The old host is pushed its routes without the mailbox.
    assert_eq!(routes_of(&home.next("routes").await), []);
    let mut lap = s.v2(&laptop, "v2-laptop", 8, &[&desk]).await;
    assert_eq!(routes_of(&lap.next("routes").await), [(desk.clone(), g4)]);
    let again = lap.next("notify").await;
    assert_eq!(
        (
            again["message_id"].as_str(),
            again["binding_version"].as_u64()
        ),
        (Some(id.as_str()), Some(g4))
    );
    let old = s
        .attempts()
        .await
        .into_iter()
        .find(|a| a.id == n["attempt_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        old.status, "abandoned",
        "the old host's attempt at the old generation"
    );

    // homepc's unpublish, replayed after the move, does not unbind it.
    let (code, _) = s
        .err(
            &fx.kd,
            None,
            "mailbox.unpublish",
            json!({"mailbox_id": desk, "expected_generation": g3}),
        )
        .await;
    assert_eq!(code, "conflict");
    let row = s.agent("kd", "desk").await;
    assert_eq!(
        (row.address.unwrap().host, row.binding_version as u64),
        ("laptop".to_string(), g4)
    );
    assert_eq!(
        unrevised(s.ok(&fx.kd, None, "mailbox.mine", json!({})).await),
        json!({"mailboxes": []})
    );
}

/// The answer without its route revision (checked on its own below).
fn unrevised(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("revision");
    }
    v
}

/// A host's route revision moves with every binding change that touches the host, in the same
/// transaction, and rides every snapshot and answer: `routes`, `mailbox.mine`, `mailbox.publish`,
/// `mailbox.unpublish`. A takeover moves the old host's revision too. A daemon orders snapshots
/// by it, not by when their answers arrive.
async fn the_route_revision_orders_snapshots_and_answers(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    let rev = |v: &Value| {
        v["revision"]
            .as_u64()
            .unwrap_or_else(|| panic!("no revision in {v}"))
    };
    let r0 = rev(&home.next("routes").await);
    assert_eq!(
        rev(&s.ok(&fx.kd, None, "mailbox.mine", json!({})).await),
        r0
    );
    let g = s.agent("kd", "desk").await.binding_version as u64;

    let u = s
        .ok(
            &fx.kd,
            None,
            "mailbox.unpublish",
            json!({"mailbox_id": desk, "expected_generation": g}),
        )
        .await;
    let r1 = rev(&u);
    assert!(r1 > r0, "{r1} > {r0}");
    assert_eq!(rev(&home.next("routes").await), r1);

    let p = s
        .ok(&fx.kd, None, "mailbox.publish", json!({"name": "desk"}))
        .await;
    let r2 = rev(&p);
    assert!(r2 > r1);
    assert_eq!(
        rev(&s
            .ok(&fx.kd, None, "mailbox.publish", json!({"name": "desk"}))
            .await),
        r2,
        "a no-op moves nothing"
    );
    assert_eq!(
        rev(&s.ok(&fx.kd, None, "mailbox.mine", json!({})).await),
        r2
    );
    assert_eq!(rev(&home.next("routes").await), r2);

    let laptop = s.key("kd", "laptop").await;
    s.migrate(&laptop, &[], &conde::util::new_ulid()).await;
    let before = rev(&s.ok(&laptop, None, "mailbox.mine", json!({})).await);
    let t = s
        .ok(
            &laptop,
            None,
            "mailbox.publish",
            json!({"name": "desk", "take": true}),
        )
        .await;
    assert!(rev(&t) > before, "the new host's revision moved");
    let r3 = rev(&home.next("routes").await);
    assert!(
        r3 > r2,
        "the old host's revision moved with the takeover: {r3} > {r2}"
    );
    assert_eq!(
        rev(&s.ok(&fx.kd, None, "mailbox.mine", json!({})).await),
        r3
    );
}

/// The old host applied the routes frame and reports its attempt at the old generation refused
/// before the new host's bridge has claimed anything: the notification is not ended; the attempt
/// is abandoned and re-attempted at the current route.
async fn an_outcome_at_a_moved_generation_reattempts_at_the_current_route(d: Arc<Dispatcher>) {
    moved_generation(d, "refused", Some("recipient unavailable")).await;
}

/// A's delayed `delivered` for an attempt at the generation B took over does not complete the
/// notification; it stays for B (Astra's integrated review, finding 6).
async fn a_late_delivered_at_a_moved_generation_reattempts_at_the_current_route(
    d: Arc<Dispatcher>,
) {
    moved_generation(d, "delivered", None).await;
}

async fn moved_generation(d: Arc<Dispatcher>, status: &str, reason: Option<&str>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    home.next("routes").await;
    let n = home.next("notify").await; // the DM from before the migration, at the mailbox
    let attempt = n["attempt_id"].as_str().unwrap().to_string();
    let laptop = s.key("kd", "laptop").await;
    s.migrate(&laptop, &[], &conde::util::new_ulid()).await;
    s.ok(
        &laptop,
        None,
        "mailbox.publish",
        json!({"name": "desk", "take": true}),
    )
    .await;
    assert_eq!(routes_of(&home.next("routes").await), []);
    let ack = home.outcome(&attempt, 1, status, reason).await;
    assert_eq!(ack["rejected"], false, "{ack}");
    let old = s
        .attempts()
        .await
        .into_iter()
        .find(|a| a.id == attempt)
        .unwrap();
    assert_eq!(old.status, "abandoned", "{old:?}");
    let note = blocking({
        let d = d.clone();
        move || d.with_conn(|t| t.notifications()).unwrap()
    })
    .await
    .into_iter()
    .find(|x| n["notification_id"] == x.id.as_str())
    .unwrap();
    assert_eq!(
        note.status, "pending",
        "the notification waits for the current route"
    );
    let mut lap = s.v2(&laptop, "v2-laptop-moved", 8, &[&desk]).await;
    let again = lap.next("notify").await;
    assert_eq!(again["notification_id"], n["notification_id"]);
    assert_eq!(
        again["binding_version"].as_u64(),
        Some(s.agent("kd", "desk").await.binding_version as u64)
    );
}

// --- G11 (server half) ------------------------------------------------------------------------

async fn g11_the_window_bounds_claims_while_acks_and_routes_flow(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let desk = id(s, "desk").await;
    s.migrate(&fx.kd, &[&desk], "m1").await;
    let mut home = s.v2(&fx.kd, "v2-window", 2, &[&desk]).await;
    home.next("routes").await;
    for i in 0..4 {
        s.send(&fx.ben, RELAY, "kd/desk", &format!("dm {i}")).await;
    }
    // 5 due (one from before the migration): only the window's 2 are claimed and pushed.
    let a = home.next("notify").await;
    let b = home.next("notify").await;
    home.none("notify", Duration::from_millis(400)).await;
    let attempts = s.attempts().await;
    let dispatching = |v: &[conde::store::AttemptRow]| {
        v.iter()
            .filter(|x| x.bridge_instance == "v2-window" && x.status == "dispatching")
            .count()
    };
    assert_eq!(dispatching(&attempts), 2, "{attempts:?}");
    let pending = blocking({
        let d = d.clone();
        move || d.with_conn(|t| t.notifications()).unwrap()
    })
    .await
    .into_iter()
    .filter(|n| n.recipient_name == "kd/desk" && n.status == "pending")
    .count();
    assert_eq!(pending, 3, "the rest waits on the board");

    // While the window is full, routes frames and acks are still served.
    s.ok(&fx.kd, None, "mailbox.publish", json!({"name": "scribe"}))
        .await;
    assert_eq!(
        routes_of(&home.next("routes").await).len(),
        2,
        "desk, scribe"
    );
    let bad = home
        .outcome(
            a["attempt_id"].as_str().unwrap(),
            1,
            "failed",
            Some("cannot deliver to /run/x.sock"),
        )
        .await;
    assert_eq!(
        (bad["rejected"].clone(), bad["retry"].clone()),
        (json!(true), json!(false)),
        "{bad}"
    );
    home.none("notify", Duration::from_millis(300)).await;
    // A first outcome frees one slot: exactly one more is pushed.
    let ack = home
        .outcome(a["attempt_id"].as_str().unwrap(), 1, "held", None)
        .await;
    assert_eq!(ack["rejected"], false, "{ack}");
    let c = home.next("notify").await;
    home.none("notify", Duration::from_millis(300)).await;
    let ack = home
        .outcome(
            b["attempt_id"].as_str().unwrap(),
            1,
            "failed",
            Some("transport error"),
        )
        .await;
    assert_eq!(ack["rejected"], false, "{ack}");
    let d4 = home.next("notify").await;
    home.none("notify", Duration::from_millis(300)).await;

    // The same instance reconnects with a smaller window: every attempt it has seen and not
    // settled is offered again (held a, in flight c and d4), and nothing new is claimed.
    drop(home);
    let mut again = s.v2(&fx.kd, "v2-window", 1, &[&desk]).await;
    again.next("routes").await;
    let mut offered: Vec<String> = Vec::new();
    for _ in 0..3 {
        offered.push(
            again.next("notify").await["attempt_id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    offered.sort();
    let mut expected: Vec<String> = [&a, &c, &d4]
        .iter()
        .map(|f| f["attempt_id"].as_str().unwrap().to_string())
        .collect();
    expected.sort();
    assert_eq!(offered, expected);
    again.none("notify", Duration::from_millis(400)).await;
    for f in [&c, &d4] {
        again
            .outcome(f["attempt_id"].as_str().unwrap(), 1, "delivered", None)
            .await;
    }
    // Freed: the last pending notification follows (b's retry waits for its backoff).
    let e = again.next("notify").await;
    assert!(
        ![&a, &b, &c, &d4]
            .iter()
            .any(|f| f["attempt_id"] == e["attempt_id"])
    );
    again.none("notify", Duration::from_millis(300)).await;
}

// --- refusals ---------------------------------------------------------------------------------

async fn a_migrated_host_refuses_session_addresses_and_v1_bridges(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    // A v2 bridge from a host that has not migrated is refused, as a final bad_hello.
    let mut early = s.ws(&fx.ben).await;
    early.send(json!({"v": 1, "type": "hello", "host_id": "benbox", "bridge_instance": "b2", "endpoints": [],
                      "proto": 2, "window": 4}))
        .await;
    let e = early.refused().await;
    assert_eq!(e["code"], "bad_hello", "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("not migrated"),
        "{e}"
    );

    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = &ids[0];
    home.next("routes").await;
    let mut v1 = s.ws(&fx.kd).await;
    v1.send(json!({"v": 1, "type": "hello", "host_id": "homepc", "bridge_instance": "v1-late", "endpoints": []}))
        .await;
    let e = v1.refused().await;
    assert_eq!(e["code"], "bad_hello", "{e}");
    assert!(
        e["message"].as_str().unwrap().starts_with("upgrade conde"),
        "{e}"
    );

    let mb = mailbox(desk);
    for (actor, op, body) in [
        (
            DESK,
            "message.send",
            json!({"to": {"agent": "ben/relay"}, "text": "as a session"}),
        ),
        (WORKER, "agent.whoami", json!({})),
        (mb.as_str(), "agent.register", json!({"name": "newname"})),
        (KD, "agent.pin", json!({"name": "desk", "address": DESK})),
        (mb.as_str(), "agent.rename", json!({"new": "desk2"})),
    ] {
        let (code, message) = s.err(&fx.kd, Some(actor), op, body).await;
        assert_eq!(code, "forbidden", "{op} as {actor}: {message}");
    }
    // As its mailbox the host acts normally.
    let me = s.ok(&fx.kd, Some(&mb), "agent.whoami", json!({})).await;
    assert_eq!(me["name"], "kd/desk");
    s.send(&fx.kd, &mb, "ben/relay", "as the mailbox").await;

    // Bridge ops of the v2 instance: sessions are never endpoints, reasons are the closed set.
    let instance = blocking({
        let d = d.clone();
        move || d.with_conn(|t| t.active_bridges("homepc")).unwrap()
    })
    .await
    .remove(0);
    let p = blocking({
        let (d, instance) = (d.clone(), instance.clone());
        move || {
            let uid = d.with_conn(|t| t.user_id("kd")).unwrap().unwrap();
            d.remote_principal(uid, "homepc", Some(&instance)).unwrap()
        }
    })
    .await;
    let call = |op: &str, body: Value| {
        let (d, p) = (d.clone(), p.clone());
        let req = conde::protocol::Request::new("r", op, body);
        blocking(move || d.dispatch(&p, &req))
    };
    let r = call(
        "bridge.endpoints",
        json!({"endpoints": [{"kind": "claude", "target": "s-desk-5f2c"}]}),
    )
    .await;
    assert_eq!(
        r.error.map(|e| e.code),
        Some(conde::protocol::ErrorCode::Forbidden)
    );
    let r = call(
        "bridge.endpoints",
        json!({"endpoints": [{"kind": "mailbox", "target": desk}]}),
    )
    .await;
    assert!(r.ok, "{r:?}");
    let r = call("bridge.claim", json!({"limit": 10})).await;
    assert_eq!(
        r.error.map(|e| e.code),
        Some(conde::protocol::ErrorCode::Forbidden),
        "a claim without a window"
    );
    let n = home.next("notify").await;
    let r = call(
        "bridge.report",
        json!({"attempt_id": n["attempt_id"], "outcome": "failed", "reason": "no live Claude session s-desk-5f2c"}),
    )
    .await;
    assert_eq!(
        r.error.map(|e| e.code),
        Some(conde::protocol::ErrorCode::BadRequest)
    );
}

async fn min_proto_2_refuses_every_v1_hello(d: Arc<Dispatcher>) {
    let fx = fixture(
        &d,
        ServerConfig {
            min_proto: 2,
            ..config()
        },
    )
    .await;
    let mut ws = fx.s.ws(&fx.ben).await;
    ws.send(json!({"v": 1, "type": "hello", "host_id": "benbox", "bridge_instance": "b1", "endpoints": []})).await;
    let e = ws.refused().await;
    assert_eq!(e["code"], "bad_hello", "{e}");
    assert!(
        e["message"].as_str().unwrap().starts_with("upgrade conde"),
        "{e}"
    );
    let (mut home, _) = migrated(&fx, &["desk"], 4).await;
    home.next("routes").await;
}

// --- listings, fleet, board.info, holds -------------------------------------------------------

async fn listings_show_kind_and_host_never_a_target(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let secrets = [
        "s-desk-5f2c",
        "t-worker-91aa",
        "s-lonely-77d0",
        "t-relay-3b1e",
    ];
    let check = |what: &str, v: &Value| {
        let text = v.to_string();
        for x in secrets {
            assert!(!text.contains(x), "{what} shows {x}: {text}");
        }
    };
    // Mixed board: v1 rows still carry harness bindings, and no listing shows them.
    let list = s.ok(&fx.ben, Some(RELAY), "agent.list", json!({})).await;
    check("agent.list", &list);
    let desk = list["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "kd/desk")
        .unwrap();
    assert_eq!(
        (desk["kind"].as_str(), desk["host"].as_str()),
        (Some("claude"), Some("homepc"))
    );
    check(
        "agent.resolve",
        &s.ok(
            &fx.ben,
            Some(RELAY),
            "agent.resolve",
            json!({"name": "kd/desk"}),
        )
        .await,
    );
    let prof = s
        .ok(
            &fx.ben,
            Some(RELAY),
            "profile.get",
            json!({"name": "kd/desk"}),
        )
        .await;
    check("profile.get", &prof);
    assert_eq!(prof["kind"], "claude");
    check(
        "own profile.get",
        &s.ok(&fx.kd, Some(DESK), "profile.get", json!({"name": "desk"}))
            .await,
    );
    check(
        "fleet.list",
        &s.ok(&fx.ben, Some(RELAY), "fleet.list", json!({})).await,
    );
    check(
        "own fleet.list",
        &s.ok(&fx.kd, Some(DESK), "fleet.list", json!({})).await,
    );
    let (_home, ids) = migrated(&fx, &["desk"], 4).await;
    let list = s.ok(&fx.ben, Some(RELAY), "agent.list", json!({})).await;
    check("agent.list after migration", &list);
    let desk = list["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "kd/desk")
        .unwrap();
    // the mailbox keeps the kind its registration gave it
    assert_eq!(
        (desk["kind"].as_str(), desk["host"].as_str()),
        (Some("claude"), Some("homepc"))
    );
    assert!(
        !list.to_string().contains(&ids[0]),
        "not even the mailbox id: {list}"
    );
}

async fn a_mailbox_row_is_reached_only_when_delivered(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (mut home, _) = migrated(&fx, &["desk"], 8).await;
    home.next("routes").await;
    let reached = |f: &Value| {
        let a = f["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "kd/desk")
            .unwrap();
        (a["ever_reached"].clone(), a["last_reached"].clone())
    };
    let n = home.next("notify").await; // pushed after the migration (a re-attempt at the mailbox)
    let attempt = n["attempt_id"].as_str().unwrap();
    home.outcome(attempt, 1, "accepted", None).await;
    let f = s.ok(&fx.kd, None, "fleet.list", json!({})).await;
    // Before the migration desk was a Claude row: no delivered attempt; accepted counts for codex rows only.
    assert_eq!(
        reached(&f),
        (json!(false), Value::Null),
        "accepted is not a reach for a mailbox"
    );
    home.outcome(attempt, 2, "delivered", None).await;
    let f = s.ok(&fx.kd, None, "fleet.list", json!({})).await;
    let (ever, last) = reached(&f);
    assert_eq!(ever, json!(true));
    assert!(last.is_string(), "{f}");
}

async fn board_info_names_the_board_account_and_host(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let info = fx.s.ok(&fx.kd, None, "board.info", json!({})).await;
    let default = json!({"admin_agent": null, "lobby": null, "guide": "https://conde.cloud/docs/setup",
                         "text": conde_remote::web::DEFAULT_WELCOME_TEXT});
    assert_eq!(
        info,
        json!({"name": "shared", "owner": "kd", "host": "homepc", "mailbox_only": false,
               "welcome": default})
    );
    // the workspace's welcome as the admin stored it, the defaults filled
    let d2 = d.clone();
    blocking(move || {
        d2.with_tx(|t| {
            Ok(t.set_setting("welcome", r##"{"admin_agent":"kd/desk","lobby":"#dev"}"##)?)
        })
        .unwrap()
    })
    .await;
    let admin = |on: bool| {
        let d = d.clone();
        blocking(move || {
            d.with_tx(|t| {
                let kd = t.user_id("kd")?.unwrap();
                Ok(t.set_user_admin(kd, on)?)
            })
            .unwrap()
        })
    };
    // kd is no admin yet: the stored agent is not handed out
    let info = fx.s.ok(&fx.kd, None, "board.info", json!({})).await;
    assert_eq!(
        info["welcome"],
        json!({"admin_agent": null, "lobby": "#dev", "guide": "https://conde.cloud/docs/setup",
               "text": conde_remote::web::DEFAULT_WELCOME_TEXT})
    );
    admin(true).await;
    let info = fx.s.ok(&fx.kd, None, "board.info", json!({})).await;
    assert_eq!(info["welcome"]["admin_agent"], "kd/desk", "{info}");
    admin(false).await;
    let info = fx.s.ok(&fx.kd, None, "board.info", json!({})).await;
    assert_eq!(
        info["welcome"]["admin_agent"],
        Value::Null,
        "demoted: {info}"
    );
    // a lobby that is gone is not handed out either
    let d2 = d.clone();
    blocking(move || {
        d2.with_tx(|t| Ok(t.set_setting("welcome", r##"{"lobby":"#gone"}"##)?))
            .unwrap()
    })
    .await;
    let info = fx.s.ok(&fx.kd, None, "board.info", json!({})).await;
    assert_eq!(info["welcome"]["lobby"], Value::Null, "{info}");
    let (_home, _) = migrated(&fx, &[], 4).await;
    let info = fx.s.ok(&fx.kd, None, "board.info", json!({})).await;
    assert_eq!(info["mailbox_only"], true);
    // A local board has no shared-board ops.
    let local = Dispatcher::open_in_memory().unwrap();
    let p = local.principal("kd", "box", true).unwrap();
    let r = local.dispatch(
        &p,
        &conde::protocol::Request::new("r", "board.info", json!({})),
    );
    assert_eq!(
        r.error.map(|e| e.code),
        Some(conde::protocol::ErrorCode::Forbidden)
    );
}

async fn a_held_mailbox_attempt_is_abandoned_when_the_mailbox_leaves_the_endpoints(
    d: Arc<Dispatcher>,
) {
    let fx = fixture(&d, config()).await;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    home.next("routes").await;
    let n = home.next("notify").await;
    let attempt = n["attempt_id"].as_str().unwrap().to_string();
    home.outcome(&attempt, 1, "held", None).await;
    home.send(json!({"v": 1, "type": "endpoints", "added": [], "removed": [{"kind": "mailbox", "mailbox_id": desk}]}))
        .await;
    home.none("notify", Duration::from_millis(500)).await;
    home.send(json!({"v": 1, "type": "endpoints", "added": [{"kind": "mailbox", "mailbox_id": desk}], "removed": []}))
        .await;
    let again = home.next("notify").await;
    assert_ne!(again["attempt_id"], attempt.as_str(), "re-attempted");
    let old =
        fx.s.attempts()
            .await
            .into_iter()
            .find(|a| a.id == attempt)
            .unwrap();
    assert_eq!(
        (old.status.as_str(), old.reason.as_deref()),
        ("abandoned", Some("recipient offline"))
    );
}

/// The daemon is connected, the mailbox's session is closed: no attempt is claimed for it. The
/// message goes out when the mailbox is an endpoint again, also inside the delay of an earlier
/// failure.
async fn a_mailbox_without_a_live_session_gets_no_attempt_until_it_is_back(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    home.next("routes").await;
    let first = home.next("notify").await;
    let attempt = first["attempt_id"].as_str().unwrap().to_string();
    home.outcome(&attempt, 1, "failed", Some("recipient offline"))
        .await;
    home.send(json!({"v": 1, "type": "endpoints", "added": [], "removed": [{"kind": "mailbox", "mailbox_id": desk}]}))
        .await;
    eventually("the removal recorded", || async {
        !endpoint_live(&d, &desk).await
    })
    .await;
    let made = fx.s.attempts().await.len();
    fx.s.send(&fx.ben, RELAY, "kd/desk", "while away").await;
    d.advance_clock(100 * conde::dispatch::NOTIFY_RETRY_MS);
    home.none("notify", Duration::from_millis(1500)).await;
    assert_eq!(fx.s.attempts().await.len(), made);
    d.advance_clock(-100 * conde::dispatch::NOTIFY_RETRY_MS);
    home.send(json!({"v": 1, "type": "endpoints", "added": [{"kind": "mailbox", "mailbox_id": desk}], "removed": []}))
        .await;
    let (a, b) = (home.next("notify").await, home.next("notify").await);
    let got = [&a["notification_id"], &b["notification_id"]];
    assert!(got.contains(&&first["notification_id"]), "{a} {b}");
    assert_ne!(got[0], got[1]);
}

/// The server removes the failed attempts of earlier versions after its start, and only those.
async fn failed_attempts_of_an_earlier_version_are_removed_at_the_start(d: Arc<Dispatcher>) {
    let d2 = d.clone();
    blocking(move || {
        let p = d2.principal("kd", "homepc", false).unwrap();
        for (actor, name) in [(DESK, "desk"), (WORKER, "worker")] {
            let mut req =
                conde::protocol::Request::new("r", "agent.register", json!({"name": name}));
            req.actor = Some(actor.into());
            req.idempotency_key = Some(conde::util::new_ulid());
            assert!(d2.dispatch(&p, &req).ok);
        }
        let mut req = conde::protocol::Request::new(
            "r",
            "message.send",
            json!({"to": {"agent": "worker"}, "text": "x"}),
        );
        req.actor = Some(DESK.into());
        req.idempotency_key = Some("s".into());
        assert!(d2.dispatch(&p, &req).ok);
        let n = d2.with_conn(|t| t.notifications()).unwrap().remove(0).id;
        d2.with_tx(|t| {
            for i in 0..4500 {
                let (instance, status) = match i {
                    10 => ("slack", "failed"),
                    20 => ("gone", "held"),
                    _ => ("gone", "failed"),
                };
                let id = format!("old-{i}");
                t.insert_attempt(&id, &n, instance, 1, "homepc", "")?;
                t.update_attempt(&id, status, Some("no live Claude session"), None, "t")?;
            }
            Ok(())
        })
        .unwrap();
    })
    .await;
    let s = srv(&d, config()).await;
    eventually("the failed attempts removed", || async {
        s.attempts().await.len() == 2
    })
    .await;
    let left: Vec<String> = s.attempts().await.into_iter().map(|a| a.id).collect();
    assert_eq!(left, ["old-10", "old-20"]);
}

/// Whether the board lists `mailbox` among the host's live endpoints.
async fn endpoint_live(d: &Arc<Dispatcher>, mailbox: &str) -> bool {
    let (d, m) = (d.clone(), mailbox.to_string());
    blocking(move || d.with_conn(|t| t.endpoint_rows()).unwrap())
        .await
        .iter()
        .any(|e| e.target == m)
}

/// A hold that reaches the board after its mailbox left the endpoints (the removal was recorded
/// while the attempt was dispatching) is abandoned as the removal would have abandoned it.
async fn a_hold_reported_after_its_mailbox_left_is_abandoned(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    home.next("routes").await;
    let n = home.next("notify").await;
    let attempt = n["attempt_id"].as_str().unwrap().to_string();
    home.send(json!({"v": 1, "type": "endpoints", "added": [], "removed": [{"kind": "mailbox", "mailbox_id": desk}]}))
        .await;
    eventually("the removal recorded", || async {
        !endpoint_live(&d, &desk).await
    })
    .await;
    let a =
        fx.s.attempts()
            .await
            .into_iter()
            .find(|a| a.id == attempt)
            .unwrap();
    assert_eq!(
        a.status, "dispatching",
        "the removal leaves a dispatching attempt alone"
    );
    home.outcome(&attempt, 1, "held", None).await;
    let a =
        fx.s.attempts()
            .await
            .into_iter()
            .find(|a| a.id == attempt)
            .unwrap();
    assert_eq!(
        (a.status.as_str(), a.reason.as_deref()),
        ("abandoned", Some("recipient offline"))
    );
}

/// A mailbox that leaves and comes back, then a hold, all sent back to back: the board records
/// them in that order, so the hold finds its mailbox live and is kept.
async fn a_hold_reported_after_its_mailbox_came_back_is_kept(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    home.next("routes").await;
    let n = home.next("notify").await;
    let attempt = n["attempt_id"].as_str().unwrap().to_string();
    let mb = json!([{"kind": "mailbox", "mailbox_id": desk}]);
    home.send(json!({"v": 1, "type": "endpoints", "added": [], "removed": mb}))
        .await;
    home.send(json!({"v": 1, "type": "endpoints", "added": mb, "removed": []}))
        .await;
    home.outcome(&attempt, 1, "held", None).await;
    let a =
        fx.s.attempts()
            .await
            .into_iter()
            .find(|a| a.id == attempt)
            .unwrap();
    assert_eq!((a.status.as_str(), a.reason.as_deref()), ("held", None));
    assert!(endpoint_live(&d, &desk).await);
}

/// A new bridge instance of the host (a daemon restart) abandons and re-offers only the old
/// instance's attempts whose notification is still open. A delivered notification keeps its
/// delivered attempt; one the recipient already read keeps its accepted or held attempt and
/// is settled as read, never re-attempted.
async fn a_takeover_abandons_only_open_attempts(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    home.next("routes").await;
    let me = mailbox(&desk);
    let read = |id: Value| s.ok(&fx.kd, Some(me.as_str()), "message.read", json!({"id": id}));
    // Delivered, then read.
    let delivered = home.next("notify").await; // the DM from before the migration
    home.outcome(
        delivered["attempt_id"].as_str().unwrap(),
        1,
        "delivered",
        None,
    )
    .await;
    read(delivered["message_id"].clone()).await;
    // Accepted without a receipt, then read.
    let id = s.send(&fx.ben, RELAY, "kd/desk", "accepted and read").await;
    let accepted = home.notify_for(&id).await;
    home.outcome(
        accepted["attempt_id"].as_str().unwrap(),
        1,
        "accepted",
        None,
    )
    .await;
    read(json!(id)).await;
    // Held, then read.
    let id = s.send(&fx.ben, RELAY, "kd/desk", "held and read").await;
    let held = home.notify_for(&id).await;
    home.outcome(held["attempt_id"].as_str().unwrap(), 1, "held", None)
        .await;
    read(json!(id)).await;
    // Accepted, not read: still open.
    let id = s.send(&fx.ben, RELAY, "kd/desk", "still open").await;
    let open = home.notify_for(&id).await;
    home.outcome(open["attempt_id"].as_str().unwrap(), 1, "accepted", None)
        .await;

    let mut next = s.v2(&fx.kd, "v2-after-restart", 8, &[&desk]).await;
    next.next("routes").await;
    let again = next.next("notify").await;
    assert_eq!(
        again["notification_id"], open["notification_id"],
        "only the open one is re-offered: {again}"
    );
    assert_ne!(again["attempt_id"], open["attempt_id"]);
    next.none("notify", Duration::from_millis(300)).await;

    let attempts = s.attempts().await;
    let attempt = |n: &Value| {
        let a = attempts
            .iter()
            .find(|a| n["attempt_id"] == a.id.as_str())
            .unwrap();
        (a.status.clone(), a.reason.clone())
    };
    assert_eq!(attempt(&delivered), ("delivered".into(), None));
    assert_eq!(attempt(&accepted), ("accepted".into(), None));
    assert_eq!(attempt(&held), ("held".into(), None));
    assert_eq!(
        attempt(&open),
        ("abandoned".into(), Some("bridge instance gone".into()))
    );
    let notes = blocking({
        let d = d.clone();
        move || d.with_conn(|t| t.notifications()).unwrap()
    })
    .await;
    let status = |n: &Value| {
        notes
            .iter()
            .find(|x| n["notification_id"] == x.id.as_str())
            .unwrap()
            .status
            .clone()
    };
    assert_eq!(
        [
            status(&delivered),
            status(&accepted),
            status(&held),
            status(&open)
        ],
        ["delivered", "read", "read", "dispatching"]
    );
}

/// The notification of `n` (a notify frame), as the board holds it.
async fn note_of(d: &Arc<Dispatcher>, n: &Value) -> String {
    let d = d.clone();
    let all = blocking(move || d.with_conn(|t| t.notifications()).unwrap()).await;
    all.into_iter()
        .find(|x| n["notification_id"] == x.id.as_str())
        .unwrap()
        .status
}

/// A hold whose message the recipient has read is not abandoned when its mailbox leaves the
/// endpoints: the notification settles as read, the attempt stays held, and it is never
/// offered again, not even to the same instance reconnecting.
async fn a_read_hold_is_kept_when_the_mailbox_leaves_the_endpoints(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let desk = id(s, "desk").await;
    s.migrate(&fx.kd, &[&desk], "m-read-hold").await;
    let mut home = s.v2(&fx.kd, "v2-read-hold", 8, &[&desk]).await;
    home.next("routes").await;
    let n = home.next("notify").await;
    let attempt = n["attempt_id"].as_str().unwrap().to_string();
    home.outcome(&attempt, 1, "held", None).await;
    s.ok(
        &fx.kd,
        Some(mailbox(&desk).as_str()),
        "message.read",
        json!({"id": n["message_id"]}),
    )
    .await;
    home.send(json!({"v": 1, "type": "endpoints", "added": [], "removed": [{"kind": "mailbox", "mailbox_id": desk}]}))
        .await;
    eventually("the removal recorded", || async {
        !endpoint_live(&d, &desk).await
    })
    .await;
    home.none("notify", Duration::from_millis(300)).await;
    let a = s
        .attempts()
        .await
        .into_iter()
        .find(|a| a.id == attempt)
        .unwrap();
    assert_eq!(
        (a.status.as_str(), a.reason.as_deref()),
        ("held", None),
        "the attempt is left as it is"
    );
    assert_eq!(note_of(&d, &n).await, "read");
    drop(home);
    let mut again = s.v2(&fx.kd, "v2-read-hold", 8, &[&desk]).await;
    again.next("routes").await;
    again.none("notify", Duration::from_millis(300)).await;
}

/// An outcome A reports after B took over the mailbox, for a message the recipient has read
/// meanwhile: the notification settles as read, the attempt is left as it is and nothing is
/// re-attempted at B.
async fn a_late_outcome_at_a_moved_generation_keeps_a_read_notification_read(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    home.next("routes").await;
    let n = home.next("notify").await;
    let attempt = n["attempt_id"].as_str().unwrap().to_string();
    s.ok(
        &fx.kd,
        Some(mailbox(&desk).as_str()),
        "message.read",
        json!({"id": n["message_id"]}),
    )
    .await;
    let laptop = s.key("kd", "laptop").await;
    s.migrate(&laptop, &[], &conde::util::new_ulid()).await;
    s.ok(
        &laptop,
        None,
        "mailbox.publish",
        json!({"name": "desk", "take": true}),
    )
    .await;
    assert_eq!(routes_of(&home.next("routes").await), []);
    let ack = home
        .outcome(&attempt, 1, "failed", Some("transport error"))
        .await;
    assert_eq!(ack["rejected"], false, "{ack}");
    let a = s
        .attempts()
        .await
        .into_iter()
        .find(|a| a.id == attempt)
        .unwrap();
    assert_eq!(
        (a.status.as_str(), a.reason.as_deref()),
        ("dispatching", None),
        "the attempt is left as it is"
    );
    assert_eq!(note_of(&d, &n).await, "read");
    let mut lap = s.v2(&laptop, "v2-laptop-read", 8, &[&desk]).await;
    lap.next("routes").await;
    lap.none("notify", Duration::from_millis(300)).await;
}

// --- the SQLite file of a v1 board ------------------------------------------------------------

#[test]
fn an_old_sqlite_board_is_rebuilt_to_accept_mailboxes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conde.db");
    let old = include_str!("../src/store/sqlite_schema.sql")
        .replace("'human', 'mailbox')", "'human')")
        .replace(",\n    mailbox_only INTEGER NOT NULL DEFAULT 0\n", "\n");
    assert!(!old.contains("mailbox_only") && !old.contains("'mailbox'"));
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(&old).unwrap();
        c.execute_batch(
            "INSERT INTO users(name) VALUES ('kd');
             INSERT INTO hosts(host_id, user_id) VALUES ('homepc', 1);
             INSERT INTO agents(agent_id, owner_id, name_lower, address_kind, address_target, host_id, binding_version,
                                pinned_address)
                 VALUES ('A1', 1, 'desk', 'claude', 's1', 'homepc', 3, 'claude:s1@homepc');
             INSERT INTO agents(agent_id, owner_id, name_lower) VALUES ('A2', 1, 'other');
             INSERT INTO messages(message_id, sender_agent_id, recipient_agent_id, text, created_at)
                 VALUES ('M1', 'A1', 'A2', 'hi', '2026-10-09T00:00:00.000Z');",
        )
        .unwrap();
        let refused = c.execute(
            "UPDATE agents SET address_kind = 'mailbox' WHERE agent_id = 'A1'",
            [],
        );
        assert!(refused.is_err(), "the old CHECK refuses a mailbox");
    }
    let d = Dispatcher::open(&path).unwrap();
    let a = d.with_conn(|t| t.agent_by_id("A1")).unwrap().unwrap();
    assert_eq!(
        (a.binding_version, a.pinned.as_deref()),
        (3, Some("claude:s1@homepc")),
        "rows kept"
    );
    d.with_tx(|t| {
        t.set_binding(
            "A1",
            Some(&conde::address::Address::parse("mailbox:A1@homepc", "homepc").unwrap()),
        )?;
        t.set_host_mailbox_only("homepc")?;
        Ok(())
    })
    .unwrap();
    let a = d.with_conn(|t| t.agent_by_id("A1")).unwrap().unwrap();
    assert_eq!(a.address.unwrap().to_string(), "mailbox:A1@homepc");
    assert!(d.with_conn(|t| t.host_mailbox_only("homepc")).unwrap());
    assert_eq!(
        d.with_conn(|t| t.message_by_id("M1"))
            .unwrap()
            .unwrap()
            .sender,
        "kd/desk"
    );
    drop(d);
    let c = rusqlite::Connection::open(&path).unwrap();
    assert!(
        !c.prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert_eq!(
        c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    let indexes: i64 = c
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'agents_by_address'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(indexes, 1);
    // Opening again leaves the rebuilt table alone.
    drop(c);
    Dispatcher::open(&path).unwrap();
}

/// The welcome's lobby, whatever its name, is joined on a name's first publish (as `#lobby`
/// is), so the `Team channel:` line's `conde read` works.
async fn publishing_joins_the_welcomes_lobby(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    fx.s.ok(
        &fx.kd,
        Some(DESK),
        "channel.create",
        json!({"channel": "#team"}),
    )
    .await;
    let d2 = d.clone();
    blocking(move || {
        d2.with_tx(|t| Ok(t.set_setting("welcome", r##"{"lobby":"#team"}"##)?))
            .unwrap()
    })
    .await;
    let (_home, _) = migrated(&fx, &[], 4).await;
    fx.s.ok(&fx.kd, None, "mailbox.publish", json!({"name": "scribe"}))
        .await;
    let scribe = fx.s.agent("kd", "scribe").await;
    let d2 = d.clone();
    let member = blocking(move || {
        d2.with_conn(|t| {
            let team = t.channel_by_name("team")?.unwrap();
            t.read_seq(&team.id, &scribe.id)
        })
        .unwrap()
    })
    .await;
    assert!(
        member.is_some(),
        "kd/scribe joined #team on its first publish"
    );
}

/// The kind a board up to 0.5.30 does not know travels in a field of its own; this one keeps it.
async fn a_newer_kind_is_kept(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let (_home, ids) = migrated(&fx, &["desk"], 4).await;
    let body = json!({"name": "desk", "newer_kind": "antigravity"});
    fx.s.ok(&fx.kd, None, "mailbox.publish", body).await;
    let kind = blocking(move || {
        d.with_conn(|tx| tx.agent_by_id(&ids[0]))
            .unwrap()
            .unwrap()
            .actor_kind
    });
    assert_eq!(kind.await.as_deref(), Some("antigravity"));
}

/// A publish refused for a name bound on another host (no take) writes nothing: the kind it
/// carried is not kept.
async fn a_refused_publish_leaves_the_kind_as_it_was(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (_home, ids) = migrated(&fx, &["desk"], 4).await;
    let kind_of = |d: Arc<Dispatcher>, id: String| {
        blocking(move || {
            d.with_conn(|tx| tx.agent_by_id(&id))
                .unwrap()
                .unwrap()
                .actor_kind
        })
    };
    assert_eq!(
        kind_of(d.clone(), ids[0].clone()).await.as_deref(),
        Some("claude")
    );
    let laptop = s.key("kd", "laptop").await;
    s.migrate(&laptop, &[], &conde::util::new_ulid()).await;
    let (code, _) = s
        .err(
            &laptop,
            None,
            "mailbox.publish",
            json!({"name": "desk", "kind": "codex"}),
        )
        .await;
    assert_eq!(code, "conflict", "published on homepc: --take is needed");
    assert_eq!(
        kind_of(d.clone(), ids[0].clone()).await.as_deref(),
        Some("claude")
    );
}

// --- service notices (service.notify) -----------------------------------------------------------

const NOTICE: &str = "New question on the Acme workspace: where is the signed SOW?";
const LINK: &str = "https://praxia.example/w/acme/q/123";

/// praxia, a service with its sender row praxia/praxy and a key on host praxy; levente-szabo
/// (levente.szabo@dakai.io, Slack member U0LEV) with `levente-szabo/praxy` published on host
/// vm-agent-levente (migrated, no bridge yet); oliver with no praxy.
struct Notices {
    s: Srv,
    praxia: Key,
    lev: Key,
    /// The praxy's mailbox id.
    mailbox: String,
}

async fn notices(d: &Arc<Dispatcher>) -> Notices {
    use conde_remote::web::WebStore;
    let s = srv(d, config()).await;
    let d2 = d.clone();
    let made = blocking(move || {
        conde::web_store::WebBoard::new(d2)
            .create_service("praxia", "praxy", "Praxy")
            .unwrap()
    })
    .await;
    assert_eq!(
        made,
        conde_remote::web::ServiceRow::Created("praxia/praxy".into())
    );
    let praxia = s.key("praxia", "praxy").await;
    let lev = s.key("levente-szabo", "vm-agent-levente").await;
    s.key("oliver", "desktop").await;
    let d2 = d.clone();
    blocking(move || {
        d2.with_tx(|t| {
            let uid = t.user_id("levente-szabo")?.unwrap();
            t.set_user_email(uid, Some("Levente.Szabo@dakai.io"))?;
            t.set_user_slack(uid, "U0LEV", "admin")?;
            Ok(())
        })
        .unwrap()
    })
    .await;
    s.migrate(&lev, &[], &conde::util::new_ulid()).await;
    s.ok(&lev, None, "mailbox.publish", json!({"name": "praxy"}))
        .await;
    let mailbox = s.agent("levente-szabo", "praxy").await.id;
    Notices {
        s,
        praxia,
        lev,
        mailbox,
    }
}

impl Notices {
    /// `service.presence {to}` with the service's key.
    async fn presence(&self, to: &str) -> Value {
        self.s
            .rpc(
                &self.praxia,
                None,
                "service.presence",
                json!({"to": to}),
                None,
            )
            .await
    }

    async fn notify(&self, to: &str, text: &str, link: &str, event: &str) -> Value {
        self.s
            .rpc(
                &self.praxia,
                None,
                "service.notify",
                json!({"to": to, "text": text, "link": link}),
                Some(event),
            )
            .await
    }

    /// A notice that must be accepted: its result.
    async fn ok(&self, to: &str) -> Value {
        let r = self
            .notify(to, NOTICE, LINK, &conde::util::new_ulid())
            .await;
        assert_eq!(r["ok"], true, "{r}");
        r["result"].clone()
    }

    /// The notifications of the message: (recipient name, kind, status).
    async fn notifications(&self, message_id: &str) -> Vec<(String, String, String)> {
        let d = self.s.d.clone();
        let all = blocking(move || d.with_conn(|t| t.notifications()).unwrap()).await;
        all.into_iter()
            .filter(|n| n.message_id == message_id)
            .map(|n| (n.recipient_name, n.kind, n.status))
            .collect()
    }

    /// The message ids the Slack worker would send now.
    async fn slack_due(&self) -> Vec<String> {
        let d = self.s.d.clone();
        blocking(move || {
            let now = d.now_ms();
            d.with_conn(|t| t.slack_due(now, now - conde::slack::MAX_AGE_MS, 20))
                .unwrap()
        })
        .await
        .into_iter()
        .map(|n| n.message_id)
        .collect()
    }
}

/// A published praxy whose bridge heartbeats and lists its mailbox live gets the notice as a
/// DM from the service row, the line and the link, and its bridge the notify; nothing for the
/// human, nothing for Slack.
async fn a_notice_reaches_the_reachable_public_agent(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    let mut ws = n.s.v2(&n.lev, "v2-lev", 4, &[&n.mailbox]).await;
    let r = n.ok("levente.szabo@dakai.io").await;
    assert_eq!(
        (r["to"].as_str(), r["via"].as_str()),
        (Some("levente-szabo/praxy"), Some("agent")),
        "{r}"
    );
    let mid = r["message_id"].as_str().unwrap();
    let notify = ws.notify_for(mid).await;
    assert_eq!(
        notify["endpoint"],
        json!({"kind": "mailbox", "mailbox_id": n.mailbox})
    );
    let d2 = d.clone();
    let id = mid.to_string();
    let m = blocking(move || d2.with_conn(|t| t.message_by_id(&id)).unwrap().unwrap()).await;
    assert_eq!(
        (m.sender.as_str(), m.text.as_str(), m.page.as_deref()),
        ("praxia/praxy", &*format!("{NOTICE}\n{LINK}"), None)
    );
    let rows = n.notifications(mid).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].0.as_str(), rows[0].1.as_str()),
        ("levente-szabo/praxy", "dm")
    );
    assert!(n.slack_due().await.is_empty());
    // the owner name reaches the same agent
    let r = n.ok("levente-szabo").await;
    assert_eq!(r["via"], "agent", "{r}");
}

/// Connected is not reachable: a heartbeat without the mailbox's endpoint, an endpoint whose
/// bridge stopped heartbeating, and a person with no praxy each get a `blocked` page to their
/// human, which the Slack worker sends.
async fn a_notice_pages_the_human_when_the_agent_is_not_reachable(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    let human = |r: &Value| {
        assert_eq!(
            (r["to"].as_str(), r["via"].as_str()),
            (Some("levente-szabo/human"), Some("human")),
            "{r}"
        );
        r["message_id"].as_str().unwrap().to_string()
    };
    // a heartbeat, no endpoint: the session is down
    let ws = n.s.v2(&n.lev, "v2-lev-a", 4, &[]).await;
    let first = human(&n.ok("levente.szabo@dakai.io").await);
    drop(ws);
    // the endpoint, but no heartbeat within the TTL
    let _ws = n.s.v2(&n.lev, "v2-lev-b", 4, &[&n.mailbox]).await;
    d.advance_clock(conde::ops::web::ONLINE_TTL_MS + 1_000);
    let second = human(&n.ok("levente-szabo").await);
    for mid in [&first, &second] {
        let rows = n.notifications(mid).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            (rows[0].0.as_str(), rows[0].1.as_str()),
            ("levente-szabo/human", "dm")
        );
        let (d2, id) = (d.clone(), mid.to_string());
        let m = blocking(move || d2.with_conn(|t| t.message_by_id(&id)).unwrap().unwrap()).await;
        assert_eq!(m.page.as_deref(), Some("blocked"));
    }
    let due = n.slack_due().await;
    assert!(due.contains(&first) && due.contains(&second), "{due:?}");
    // no praxy at all
    let r = n.ok("oliver").await;
    assert_eq!(
        (r["to"].as_str(), r["via"].as_str()),
        (Some("oliver/human"), Some("human")),
        "{r}"
    );
}

/// A live mailbox under the old default name is not the person's public agent: the notice goes
/// to the human, so nothing addressed by the old name is mistaken for the person's agent.
async fn a_live_vm_agent_is_no_longer_the_public_agent(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    let ol = n.s.key("oliver", "vm-agent-oliver").await;
    n.s.migrate(&ol, &[], &conde::util::new_ulid()).await;
    n.s.ok(&ol, None, "mailbox.publish", json!({"name": "vm.agent"}))
        .await;
    let old = n.s.agent("oliver", "vm.agent").await.id;
    let _ws = n.s.v2(&ol, "v2-ol", 4, &[&old]).await;
    let r = n.ok("oliver").await;
    assert_eq!(
        (r["to"].as_str(), r["via"].as_str()),
        (Some("oliver/human"), Some("human")),
        "{r}"
    );
}

/// An unknown person, a text that is empty, over 140 characters or not one line, a link that is
/// not https, and a credential whose user has no service row are refused, and nothing is sent.
async fn service_notify_refuses_a_bad_person_text_or_link(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    let long = "x".repeat(conde::ops::paging::PAGE_CHARS + 1);
    let cases = [
        ("nobody@dakai.io", NOTICE, LINK, "not_found"),
        ("nobody", NOTICE, LINK, "not_found"),
        ("levente-szabo", "", LINK, "bad_request"),
        ("levente-szabo", long.as_str(), LINK, "bad_request"),
        ("levente-szabo", "two\nlines", LINK, "bad_request"),
        (
            "levente-szabo",
            NOTICE,
            "http://praxia.example/q/1",
            "bad_request",
        ),
        (
            "levente-szabo",
            NOTICE,
            "https://praxia.example/a b",
            "bad_request",
        ),
    ];
    for (to, text, link, code) in cases {
        let r = n.notify(to, text, link, &conde::util::new_ulid()).await;
        assert_eq!(
            (r["ok"].as_bool(), r["error"]["code"].as_str()),
            (Some(false), Some(code)),
            "{to} {text:?} {link}: {r}"
        );
    }
    let r =
        n.s.rpc(
            &n.lev,
            None,
            "service.notify",
            json!({"to": "oliver", "text": NOTICE, "link": LINK}),
            Some("e-1"),
        )
        .await;
    assert_eq!(r["error"]["code"], "forbidden", "{r}");
    let d2 = d.clone();
    let count = blocking(move || d2.with_conn(|t| t.message_count()).unwrap()).await;
    assert_eq!(count, 0, "nothing was sent");
}

/// Praxia's event id is the idempotency key: a repeat answers the first answer and stores no
/// second message; the same id with another body is a conflict.
async fn the_same_event_id_is_answered_once_without_a_second_message(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    let first = n.notify("levente-szabo", NOTICE, LINK, "evt-42").await;
    assert_eq!(first["ok"], true, "{first}");
    let again = n.notify("levente-szabo", NOTICE, LINK, "evt-42").await;
    assert_eq!(again["result"], first["result"]);
    let d2 = d.clone();
    let count = blocking(move || d2.with_conn(|t| t.message_count()).unwrap()).await;
    assert_eq!(count, 1);
    let other = n
        .notify("levente-szabo", "another line", LINK, "evt-42")
        .await;
    assert_eq!(other["error"]["code"], "conflict", "{other}");
}

/// A machine record of `user` on `host`, joined (minted), as an adopted host's is; the user id.
async fn machine_record(d: &Arc<Dispatcher>, user: &str, host: &str) -> i64 {
    let (d, user, host) = (d.clone(), user.to_string(), host.to_string());
    blocking(move || {
        d.with_tx(|t| {
            let uid = t.user_id(&user)?.unwrap();
            t.machine_request(&conde::store::NewMachine {
                user_id: uid,
                host_id: &host,
                owner_object_id: "oid-x",
                vm_size: "Standard_B2as_v2",
                minted_at: Some("2026-11-05T22:00:00.000Z"),
            })?;
            Ok(uid)
        })
        .unwrap()
    })
    .await
}

async fn machine_of(d: &Arc<Dispatcher>, uid: i64) -> conde::store::MachineRow {
    let d = d.clone();
    blocking(move || d.with_conn(|t| t.machine_of_user(uid)).unwrap().unwrap()).await
}

/// The reachability rule's sign-in clause: a record that says the Claude sign-in expired makes
/// the live agent not reachable, so the notice pages the person; no record, a record without
/// sign-in state, or another flow's expiry change nothing.
async fn a_notice_pages_the_human_when_the_claude_sign_in_is_known_expired(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    let mut ws = n.s.v2(&n.lev, "v2-lev", 4, &[&n.mailbox]).await;
    // the first routes frame follows the hello's endpoints
    ws.next("routes").await;
    assert_eq!(n.ok("levente-szabo").await["via"], "agent", "no record");
    let uid = machine_record(&d, "levente-szabo", "vm-agent-levente").await;
    let cases = [
        (None, "agent"),
        (
            Some(r#"{"claude":"ok","github":"expired","codex":"ok"}"#),
            "agent",
        ),
        (
            Some(r#"{"claude":"expiring","github":"ok","codex":"ok"}"#),
            "agent",
        ),
        (
            Some(r#"{"claude":"expired","github":"ok","codex":"ok"}"#),
            "human",
        ),
    ];
    for (sign_in, via) in cases {
        let d2 = d.clone();
        blocking(move || {
            d2.with_tx(|t| Ok(t.machine_set_sign_in(uid, sign_in)?))
                .unwrap()
        })
        .await;
        let r = n.ok("levente-szabo").await;
        assert_eq!(r["via"], via, "{sign_in:?}: {r}");
    }
}

/// The startup exchange: the first endpoints listing that has the person's published praxy
/// live on the record's host sends one DM from the person's human row to the agent; a later
/// listing sends none; the agent's reply to it (allowed to the human for this one message) marks
/// the machine ready; another agent's reply and another DM to the human do not.
async fn the_startup_probe_is_sent_once_on_the_first_live_endpoint_and_the_reply_marks_ready(
    d: Arc<Dispatcher>,
) {
    let n = notices(&d).await;
    // another agent of the person on the host, published before the host had its record
    n.s.ok(&n.lev, None, "mailbox.publish", json!({"name": "desk"}))
        .await;
    let uid = machine_record(&d, "levente-szabo", "vm-agent-levente").await;
    let mut ws = n.s.v2(&n.lev, "v2-a", 4, &[]).await;
    // the first routes frame follows the hello's endpoints
    ws.next("routes").await;
    assert_eq!(
        machine_of(&d, uid).await.probe_id,
        None,
        "the session is not up"
    );
    drop(ws);
    let mut ws = n.s.v2(&n.lev, "v2-b", 4, &[&n.mailbox]).await;
    ws.next("routes").await;
    let probe = machine_of(&d, uid).await.probe_id.expect("the probe");
    let (d2, id) = (d.clone(), probe.clone());
    let m = blocking(move || d2.with_conn(|t| t.message_by_id(&id)).unwrap().unwrap()).await;
    assert_eq!(
        (m.sender.as_str(), m.text.as_str()),
        ("levente-szabo/human", conde::ops::machines::PROBE_TEXT)
    );
    let notify = ws.notify_for(&probe).await;
    assert_eq!(
        notify["endpoint"],
        json!({"kind": "mailbox", "mailbox_id": n.mailbox})
    );
    drop(ws);
    let mut ws = n.s.v2(&n.lev, "v2-c", 4, &[&n.mailbox]).await;
    ws.next("routes").await;
    assert_eq!(machine_of(&d, uid).await.probe_id.as_deref(), Some(&*probe));
    let d2 = d.clone();
    assert_eq!(
        blocking(move || d2.with_conn(|t| t.message_count()).unwrap()).await,
        1,
        "one probe"
    );
    let me = format!("mailbox:{}", n.mailbox);
    // a DM to the human that does not answer the probe is refused as before
    let r =
        n.s.rpc(
            &n.lev,
            Some(&me),
            "message.send",
            json!({"to": {"agent": "levente-szabo/human"}, "text": "hello"}),
            Some("m-1"),
        )
        .await;
    assert_eq!(r["error"]["code"], "forbidden", "{r}");
    // another agent of the person cannot answer it
    let desk = n.s.agent("levente-szabo", "desk").await.id;
    let r =
        n.s.rpc(
            &n.lev,
            Some(&format!("mailbox:{desk}")),
            "message.send",
            json!({"to": {"agent": "levente-szabo/human"}, "text": "here", "reply_to": probe}),
            Some("m-2"),
        )
        .await;
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(machine_of(&d, uid).await.ready_at, None);
    let r = n.presence("levente-szabo").await;
    assert_eq!(r["result"]["state"], "connected", "{r}");
    // the agent's own reply marks it ready
    n.s.ok(
        &n.lev,
        Some(&me),
        "message.send",
        json!({"to": {"agent": "levente-szabo/human"}, "text": "here", "reply_to": probe}),
    )
    .await;
    assert!(machine_of(&d, uid).await.ready_at.is_some());
    let r = n.presence("levente-szabo").await;
    assert_eq!(r["result"]["state"], "ready", "{r}");
}

/// A service reads a person's presence by board user name or sign-in email: the state, the
/// sign-in flows and the VM identity, nothing else. A person without a machine, or no such person, is not found; a
/// key without a service row is refused; `machine.status` takes no bearer request, a service's
/// included.
async fn a_service_reads_a_persons_presence_and_nothing_else(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    let uid = machine_record(&d, "levente-szabo", "vm-agent-levente").await;
    let flows = r#"{"claude":"expired","github":"ok","codex":"ok"}"#;
    let d2 = d.clone();
    blocking(move || {
        d2.with_tx(|t| Ok(t.machine_set_sign_in(uid, Some(flows))?))
            .unwrap()
    })
    .await;
    for to in ["levente-szabo", "Levente.Szabo@dakai.io"] {
        let r = n.presence(to).await;
        assert_eq!(r["ok"], true, "{to}: {r}");
        assert_eq!(
            r["result"],
            json!({"state": "up", "sign_in": {"claude": "expired", "github": "ok", "codex": "ok"},
                   "principal_id": null}),
            "{to}"
        );
    }
    for to in ["oliver", "nobody@dakai.io", "nobody"] {
        let r = n.presence(to).await;
        assert_eq!(r["error"]["code"], "not_found", "{to}: {r}");
    }
    let r =
        n.s.rpc(
            &n.lev,
            None,
            "service.presence",
            json!({"to": "levente-szabo"}),
            None,
        )
        .await;
    assert_eq!(r["error"]["code"], "forbidden", "{r}");
    for (key, body) in [
        (&n.praxia, json!({"owner": "levente-szabo"})),
        (&n.lev, json!({})),
    ] {
        let r = n.s.rpc(key, None, "machine.status", body, None).await;
        assert_eq!(r["error"]["code"], "forbidden", "{r}");
    }
}

/// `service.presence` always carries `principal_id`: an explicit null while the record has no VM
/// identity, the identity once it has one. A missing key would read as an older board.
async fn presence_always_carries_the_principal_key(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    let uid = machine_record(&d, "levente-szabo", "vm-agent-levente").await;
    let r = n.presence("levente-szabo").await;
    let result = r["result"].as_object().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(result.get("principal_id"), Some(&Value::Null), "{r}");
    let d2 = d.clone();
    blocking(move || {
        d2.with_tx(|t| Ok(t.machine_set_principal(uid, "oid-vm-l")?))
            .unwrap()
    })
    .await;
    let r = n.presence("Levente.Szabo@dakai.io").await;
    assert_eq!(r["result"]["principal_id"], "oid-vm-l", "{r}");
}

/// `service.presence` answers the sign-in flows the machine's bridge reported, as stored.
async fn a_service_reads_the_sign_in_its_machine_reported(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    machine_record(&d, "levente-szabo", "vm-agent-levente").await;
    let mut ws = n.s.v2(&n.lev, "inst-p", 4, &[&n.mailbox]).await;
    let flows = json!({"claude": "expiring", "github": "expired", "codex": "ok"});
    ws.send(
        json!({"v": 1, "type": "machine_event", "state": "needs_sign_in", "flow": "github",
                   "flows": flows}),
    )
    .await;
    let mut last = Value::Null;
    for _ in 0..100 {
        last = n.presence("levente-szabo").await;
        if last["result"]["sign_in"] == flows {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(last["result"]["sign_in"], flows, "{last}");
    assert_eq!(
        last["result"].as_object().unwrap().len(),
        3,
        "state, sign_in and principal_id only: {last}"
    );
}

/// `service.presence` until its `sign_in` is `flows`.
async fn presence_with(n: &Notices, flows: &Value) -> Value {
    let mut last = Value::Null;
    for _ in 0..100 {
        last = n.presence("levente-szabo").await;
        if last["result"]["sign_in"] == *flows {
            return last["result"].clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("presence: {last}");
}

/// An `expired` Claude report makes the live agent unreachable; the machine's next check, all
/// fine, reports `signed_in` with every flow `ok`, and the person is reachable again: presence
/// reads `ready` and a notice goes to the agent.
async fn a_signed_in_report_clears_an_expired_sign_in_and_the_person_is_reachable_again(
    d: Arc<Dispatcher>,
) {
    let n = notices(&d).await;
    let uid = machine_record(&d, "levente-szabo", "vm-agent-levente").await;
    let d2 = d.clone();
    blocking(move || {
        d2.with_tx(|t| Ok(t.machine_set_ready(uid, "2026-11-06T09:00:00.000Z")?))
            .unwrap()
    })
    .await;
    let mut ws = n.s.v2(&n.lev, "v2-lev", 4, &[&n.mailbox]).await;
    ws.next("routes").await;
    let expired = json!({"claude": "expired", "github": "ok", "codex": "ok"});
    ws.send(
        json!({"v": 1, "type": "machine_event", "state": "needs_sign_in", "flow": "claude",
                   "flows": expired}),
    )
    .await;
    assert_eq!(presence_with(&n, &expired).await["state"], "connected");
    assert_eq!(n.ok("levente-szabo").await["via"], "human");

    let fine = json!({"claude": "ok", "github": "ok", "codex": "ok"});
    ws.send(json!({"v": 1, "type": "machine_event", "state": "signed_in", "flows": fine}))
        .await;
    assert_eq!(presence_with(&n, &fine).await["state"], "ready");
    assert_eq!(n.ok("levente-szabo").await["via"], "agent");
}

/// The sign-in relay is the person's page only: a bearer key is refused for every relay op, a
/// service's and the person's own alike.
async fn the_relay_ops_take_no_bearer_key_a_services_included(d: Arc<Dispatcher>) {
    let n = notices(&d).await;
    machine_record(&d, "levente-szabo", "vm-agent-levente").await;
    for key in [&n.praxia, &n.lev] {
        for (op, body) in [
            ("machine.relay.start", json!({"flow": "claude"})),
            (
                "machine.relay.code",
                json!({"relay_id": "r1", "code": "abc"}),
            ),
            ("machine.relay.cancel", json!({"relay_id": "r1"})),
        ] {
            let idem = conde::util::new_ulid();
            let r = n.s.rpc(key, None, op, body, Some(&idem)).await;
            assert_eq!(r["error"]["code"], "forbidden", "{op}: {r}");
        }
    }
}

// --- mailbox.rename -----------------------------------------------------------------------------

/// The channel members of `#dev` as ben sees them.
async fn dev_members(s: &Srv, ben: &Key) -> Vec<String> {
    let r = s
        .ok(
            ben,
            Some(RELAY),
            "channel.members",
            json!({"channel": "#dev"}),
        )
        .await;
    let mut names: Vec<String> = r["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

/// A published mailbox renamed in place keeps its id, its messages (an undelivered one stays
/// undelivered), its channel memberships and its binding; the generation and the host's
/// revision go up in the same commit and the host is woken with its routes; the new name is
/// delivered to the same mailbox, the old one is free; a replay with the same key answers the
/// same and changes nothing more.
async fn a_published_mailbox_is_renamed_in_place(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (mut home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    let g1 = s.agent("kd", "desk").await.binding_version as u64;
    let r0 = home.next("routes").await["revision"].as_u64().unwrap();
    // the DM from before the migration: pushed, never settled
    let pre = home.next("notify").await;
    let pre_id = pre["message_id"].as_str().unwrap().to_string();
    let members_before = dev_members(s, &fx.ben).await;
    assert!(
        members_before.contains(&"kd/desk".to_string()),
        "{members_before:?}"
    );

    let key = conde::util::new_ulid();
    let body = json!({"mailbox_id": desk, "expected_generation": g1, "name": "praxy"});
    let first = s
        .rpc(&fx.kd, None, "mailbox.rename", body.clone(), Some(&key))
        .await;
    assert_eq!(first["ok"], true, "{first}");
    let r = first["result"].clone();
    assert_eq!(
        unrevised(r.clone()),
        json!({"name": "praxy", "mailbox_id": desk, "route_generation": g1 + 1})
    );
    let r1 = r["revision"].as_u64().unwrap();
    assert!(r1 > r0, "{r1} > {r0}");
    // the pushed routes: the same mailbox at the new generation under the raised revision (a
    // route carries no name)
    let routes = home.next("routes").await;
    assert_eq!(routes_of(&routes), [(desk.clone(), g1 + 1)]);
    assert_eq!(routes["revision"].as_u64(), Some(r1));
    let mine = s.ok(&fx.kd, None, "mailbox.mine", json!({})).await;
    assert_eq!(
        unrevised(mine),
        json!({"mailboxes": [{"name": "praxy", "mailbox_id": desk, "route_generation": g1 + 1}]})
    );
    let renamed = s.agent("kd", "praxy").await;
    assert_eq!(renamed.id, desk);

    // the replay: the same answer, nothing raised again
    let again = s
        .rpc(&fx.kd, None, "mailbox.rename", body, Some(&key))
        .await;
    assert_eq!(again["result"], first["result"]);
    assert_eq!(s.agent("kd", "praxy").await.binding_version as u64, g1 + 1);
    home.none("routes", Duration::from_millis(300)).await;

    // the undelivered DM is still the mailbox's, under the new name
    let (d2, id) = (d.clone(), pre_id.clone());
    let m = blocking(move || d2.with_conn(|t| t.message_by_id(&id)).unwrap().unwrap()).await;
    assert_eq!(m.recipient_id.as_deref(), Some(desk.as_str()));
    assert_eq!(m.recipient.as_deref(), Some("kd/praxy"));
    let (d2, id) = (d.clone(), pre_id.clone());
    let status: Vec<String> = blocking(move || d2.with_conn(|t| t.notifications()).unwrap())
        .await
        .into_iter()
        .filter(|n| n.message_id == id)
        .map(|n| n.status)
        .collect();
    assert!(
        !status.is_empty() && status.iter().all(|s| s != "delivered"),
        "{status:?}"
    );
    // the channel membership moved with the row
    let members_after = dev_members(s, &fx.ben).await;
    assert!(
        members_after.contains(&"kd/praxy".to_string()),
        "{members_after:?}"
    );
    assert!(
        !members_after.contains(&"kd/desk".to_string()),
        "{members_after:?}"
    );
    assert_eq!(members_after.len(), members_before.len());

    // the new name reaches the same mailbox at the new generation; the old name is free
    let id = s.send(&fx.ben, RELAY, "kd/praxy", "after the rename").await;
    // the undelivered DM is attempted again at the new generation, beside the new one
    let mut seen = Vec::new();
    while !seen.iter().any(|(m, _)| *m == id) {
        let n = home.next("notify").await;
        seen.push((
            n["message_id"].as_str().unwrap().to_string(),
            n["binding_version"].as_u64(),
        ));
    }
    assert!(
        seen.iter().all(|(_, g)| *g == Some(g1 + 1)),
        "every push at the new generation: {seen:?}"
    );
    let refused = s
        .err(
            &fx.ben,
            Some(RELAY),
            "message.send",
            json!({"to": {"agent": "kd/desk"}, "text": "x"}),
        )
        .await;
    assert_eq!(
        refused,
        ("not_found".into(), "recipient unavailable: kd/desk".into())
    );
    // the same host's publish of the new name is a no-op on the same row
    let p = s
        .ok(&fx.kd, None, "mailbox.publish", json!({"name": "praxy"}))
        .await;
    assert_eq!(
        unrevised(p),
        json!({"name": "praxy", "mailbox_id": desk, "route_generation": g1 + 1})
    );
}

/// What a rename may not touch: another owner's mailbox, a mailbox routed to another host of the
/// same owner, a stale generation, the owner's human row, a name taken in the namespace,
/// `everybody` and the reserved human name. Each refusal changes nothing.
async fn a_mailbox_rename_is_refused_for_what_it_may_not_rename(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (_home, ids) = migrated(&fx, &["desk", "worker"], 8).await;
    let desk = ids[0].clone();
    let g = s.agent("kd", "desk").await.binding_version as u64;
    let rename = |name: &str, generation: u64| json!({"mailbox_id": desk, "expected_generation": generation, "name": name});
    // another owner
    s.migrate(&fx.ben, &[], &conde::util::new_ulid()).await;
    let (code, _) = s
        .err(&fx.ben, None, "mailbox.rename", rename("praxy", g))
        .await;
    assert_eq!(code, "conflict");
    // another host of the same owner
    let laptop = s.key("kd", "laptop").await;
    s.migrate(&laptop, &[], &conde::util::new_ulid()).await;
    let (code, _) = s
        .err(&laptop, None, "mailbox.rename", rename("praxy", g))
        .await;
    assert_eq!(code, "conflict");
    // a stale generation
    let (code, _) = s
        .err(&fx.kd, None, "mailbox.rename", rename("praxy", g - 1))
        .await;
    assert_eq!(code, "conflict");
    // a taken name, everybody, the reserved human name
    let (code, message) = s
        .err(&fx.kd, None, "mailbox.rename", rename("worker", g))
        .await;
    assert_eq!(code, "conflict", "{message}");
    let (code, _) = s
        .err(&fx.kd, None, "mailbox.rename", rename("everybody", g))
        .await;
    assert_eq!(code, "bad_request");
    let (code, _) = s
        .err(&fx.kd, None, "mailbox.rename", rename("human", g))
        .await;
    assert_eq!(code, "bad_request");
    // the owner's human row
    let human = s.agent("kd", "human").await;
    let (code, message) = s
        .err(
            &fx.kd,
            None,
            "mailbox.rename",
            json!({"mailbox_id": human.id, "expected_generation": human.binding_version, "name": "praxy"}),
        )
        .await;
    assert_eq!(code, "forbidden", "{message}");
    // nothing changed
    let after = s.agent("kd", "desk").await;
    assert_eq!(
        (after.id.as_str(), after.binding_version as u64),
        (desk.as_str(), g)
    );
}

/// A renamed row is the same row for a takeover from another host of the owner (it moves, with
/// its id, under its new name) and for an unpublish at its new generation.
async fn a_renamed_mailbox_is_taken_over_and_unpublished_as_itself(d: Arc<Dispatcher>) {
    let fx = fixture(&d, config()).await;
    let s = &fx.s;
    let (_home, ids) = migrated(&fx, &["desk"], 8).await;
    let desk = ids[0].clone();
    let g = s.agent("kd", "desk").await.binding_version as u64;
    s.ok(
        &fx.kd,
        None,
        "mailbox.rename",
        json!({"mailbox_id": desk, "expected_generation": g, "name": "praxy"}),
    )
    .await;
    let laptop = s.key("kd", "laptop").await;
    s.migrate(&laptop, &[], &conde::util::new_ulid()).await;
    let t = s
        .ok(
            &laptop,
            None,
            "mailbox.publish",
            json!({"name": "praxy", "take": true}),
        )
        .await;
    assert_eq!(
        unrevised(t),
        json!({"name": "praxy", "mailbox_id": desk, "route_generation": g + 2})
    );
    let u = s
        .ok(
            &laptop,
            None,
            "mailbox.unpublish",
            json!({"mailbox_id": desk, "expected_generation": g + 2}),
        )
        .await;
    assert_eq!(
        unrevised(u),
        json!({"mailbox_id": desk, "route_generation": g + 3})
    );
}

// --- an agent machine binds only its public agent ---------------------------------------------

/// Whether `owner/name` has a row on the board.
async fn has_row(d: &Arc<Dispatcher>, owner: &str, name: &str) -> bool {
    let (d, owner, name) = (d.clone(), owner.to_string(), name.to_string());
    blocking(move || {
        d.with_conn(|t| {
            let uid = t.user_id(&owner)?.unwrap();
            t.agent_by_name(uid, &name)
        })
        .unwrap()
        .is_some()
    })
    .await
}

/// A host with a machine record publishes and renames into `praxy` only; any other name from
/// it is refused with nothing left behind, unpublishing stays open, and the owner's other host
/// and an owner without a record publish dotted names as before.
async fn an_agent_machine_publishes_only_its_public_agent(d: Arc<Dispatcher>) {
    let s = srv(&d, config()).await;
    let vm = s.key("kd", "vm-agent-kd").await;
    s.migrate(&vm, &[], &conde::util::new_ulid()).await;
    // published before the host had its record, as a VM from before the rename did
    s.ok(&vm, None, "mailbox.publish", json!({"name": "vm.agent"}))
        .await;
    machine_record(&d, "kd", "vm-agent-kd").await;
    let old = s.agent("kd", "vm.agent").await;
    let rename = |id: &str, generation: i64, name: &str| json!({"mailbox_id": id, "expected_generation": generation, "name": name});
    let (code, message) = s
        .err(
            &vm,
            None,
            "mailbox.rename",
            rename(&old.id, old.binding_version, "other"),
        )
        .await;
    assert_eq!(code, "forbidden", "{message}");
    assert!(
        message.contains("vm-agent-kd is kd's agent machine"),
        "{message}"
    );
    s.ok(
        &vm,
        None,
        "mailbox.rename",
        rename(&old.id, old.binding_version, "praxy"),
    )
    .await;
    s.ok(&vm, None, "mailbox.publish", json!({"name": "praxy"}))
        .await;
    s.ok(
        &vm,
        None,
        "mailbox.publish",
        json!({"name": "praxy", "take": true}),
    )
    .await;
    let praxy = s.agent("kd", "praxy").await;
    // a worker's name, and any other shared name (the daemon's `as` reaches the board as `name`)
    for name in ["praxy.w1", "helper"] {
        let (code, message) = s
            .err(&vm, None, "mailbox.publish", json!({"name": name}))
            .await;
        assert_eq!(code, "forbidden", "{name}: {message}");
        assert!(!has_row(&d, "kd", name).await, "{name} left a row");
    }
    let (code, message) = s
        .err(
            &vm,
            None,
            "mailbox.rename",
            rename(&praxy.id, praxy.binding_version, "other"),
        )
        .await;
    assert_eq!(code, "forbidden", "{message}");
    let after = s.agent("kd", "praxy").await;
    assert_eq!(
        (after.name.as_str(), after.binding_version),
        ("praxy", praxy.binding_version)
    );
    // the owner's other host, and an owner without a record
    let laptop = s.key("kd", "laptop").await;
    s.migrate(&laptop, &[], &conde::util::new_ulid()).await;
    s.ok(&laptop, None, "mailbox.publish", json!({"name": "x.y"}))
        .await;
    let ben = s.key("ben", "benbox").await;
    s.migrate(&ben, &[], &conde::util::new_ulid()).await;
    s.ok(&ben, None, "mailbox.publish", json!({"name": "relay.two"}))
        .await;
    // unpublishing is not a bind
    s.ok(
        &vm,
        None,
        "mailbox.unpublish",
        json!({"mailbox_id": praxy.id, "expected_generation": praxy.binding_version}),
    )
    .await;
}

/// The v1 paths onto the board from a machine host: a register or pin of another name is
/// refused, and a migration that would publish one is refused whole, with nothing converted.
async fn an_agent_machine_registers_pins_and_migrates_only_its_public_agent(d: Arc<Dispatcher>) {
    let s = srv(&d, config()).await;
    let vm = s.key("kd", "vm-agent-kd").await;
    s.ok(
        &vm,
        Some("claude:s-vm-praxy"),
        "agent.register",
        json!({"name": "praxy"}),
    )
    .await;
    // bound before the host had its record
    s.ok(
        &vm,
        Some("claude:s-vm-helper"),
        "agent.register",
        json!({"name": "helper"}),
    )
    .await;
    machine_record(&d, "kd", "vm-agent-kd").await;
    let (code, message) = s
        .err(
            &vm,
            Some("claude:s-vm-w2"),
            "agent.register",
            json!({"name": "praxy.w2"}),
        )
        .await;
    assert_eq!(code, "forbidden", "{message}");
    assert!(!has_row(&d, "kd", "praxy.w2").await);
    let (code, message) = s
        .err(
            &vm,
            Some("human:kd"),
            "agent.pin",
            json!({"name": "helper", "address": "claude:s-vm-helper"}),
        )
        .await;
    assert_eq!(code, "forbidden", "{message}");
    let (praxy, helper) = (s.agent("kd", "praxy").await, s.agent("kd", "helper").await);
    let r = s
        .rpc(
            &vm,
            None,
            "host.migrate_v2",
            json!({"publish": [praxy.id, helper.id]}),
            Some(&conde::util::new_ulid()),
        )
        .await;
    assert_eq!(r["error"]["code"], "forbidden", "{r}");
    assert_eq!(s.agent("kd", "helper").await.address, helper.address);
    assert_eq!(s.agent("kd", "praxy").await.address, praxy.address);
    s.migrate(&vm, &[&praxy.id], &conde::util::new_ulid()).await;
    let after = s.agent("kd", "praxy").await;
    assert_eq!(
        after.address.map(|a| a.kind),
        Some(conde::address::Kind::Mailbox)
    );
    assert_eq!(s.agent("kd", "helper").await.address, None);
}
