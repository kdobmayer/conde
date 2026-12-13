//! The board's storage seam: one trait, two backends. SQLite (rusqlite,
//! bundled, WAL) serves local mode; Postgres serves the cloud server, where
//! several stateless replicas share one database.
//!
//! The trait is synchronous on purpose. Every op is a plain function that
//! interleaves branching with many small queries inside one transaction, and
//! both transports already run the dispatcher on blocking threads
//! (`spawn_blocking`); a sync `Tx` keeps the op code identical on both
//! backends. Consequence: `Store` and `Tx` methods must not be called from
//! inside an async task, only from a blocking thread.
//!
//! Isolation is the same on both backends: write transactions are serialized
//! (SQLite: one connection behind a mutex plus `BEGIN IMMEDIATE`; Postgres: a
//! transaction-scoped advisory lock), so read-then-write ops stay correct and
//! `commit_seq` order equals commit order, which cursor paging relies on. Read
//! transactions see one consistent snapshot.
//!
//! A `Tx` rolls back when dropped without `commit`, so a failing op leaves no
//! partial mutation, idempotency record, attachment or notification behind.

pub mod local;
pub mod postgres;
pub mod sqlite;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::sync::broadcast;

use crate::address::{Address, Kind};

#[derive(Debug, Error)]
#[error("{0}")]
pub struct StoreError(pub String);

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// One consistent snapshot; writing in it is an error on Postgres.
    Read,
    /// Serialized against every other write transaction on the board.
    Write,
}

pub trait Store: Send + Sync {
    fn begin(&self, mode: Mode) -> StoreResult<Box<dyn Tx + '_>>;
    /// Wake-ups for pending-notification pollers (see [`PendingSignal`]).
    fn pending(&self) -> &PendingSignal;
    /// "sqlite" or "postgres".
    fn backend(&self) -> &'static str;
    /// Readiness: the store answers a trivial query.
    fn ping(&self) -> bool;
    /// The concrete backend (tests reach SQLite's connection through it).
    fn as_any(&self) -> &dyn std::any::Any;
}

// --- records ------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub id: String,
    pub owner_id: i64,
    pub owner: String,
    pub name: String,
    pub display: Option<String>,
    pub address: Option<Address>,
    pub binding_version: i64,
    pub pinned: Option<String>,
    /// Its owner retired it (`conde retire`): unbound, out of the lists, its history kept.
    pub retired: bool,
    /// What the name stands for (`claude`, `codex`, `antigravity`, `human`, `service`); descriptive only,
    /// routing reads the address.
    pub actor_kind: Option<String>,
}

impl Agent {
    /// `owner/dotted.name`, the form every listing shows.
    pub fn canonical(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub fn is_human(&self) -> bool {
        self.address.as_ref().is_some_and(|a| a.kind == Kind::Human)
    }

    /// The kind the lists show: the actor kind, else the address kind.
    pub fn shown_kind(&self) -> Option<&str> {
        self.actor_kind
            .as_deref()
            .or(self.address.as_ref().map(|a| a.kind.as_str()))
    }
}

/// Builds the address from the three nullable columns; any NULL means unbound.
pub(crate) fn address_of(
    kind: Option<String>,
    target: Option<String>,
    host: Option<String>,
) -> Option<Address> {
    match (kind.as_deref().and_then(Kind::parse), target, host) {
        (Some(k), Some(t), Some(h)) => Some(Address::new(k, &t, &h)),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channel {
    pub id: String,
    pub name: String,
    /// The creating agent's id.
    pub created_by: String,
    pub topic: Option<String>,
}

/// A message with its parties' canonical names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub seq: i64,
    pub id: String,
    pub sender_id: String,
    pub sender: String,
    pub recipient_id: Option<String>,
    pub recipient: Option<String>,
    pub channel_id: Option<String>,
    pub channel: Option<String>,
    pub text: String,
    pub reply_to: Option<String>,
    pub created_at: String,
    /// `blocked` or `done` on a page to a human (`human.page`), None otherwise.
    pub page: Option<String>,
}

impl Message {
    pub fn place(&self) -> String {
        self.channel
            .as_ref()
            .map_or_else(|| "dm".to_string(), |c| format!("#{c}"))
    }

    pub fn to(&self) -> String {
        self.channel
            .as_ref()
            .map(|c| format!("#{c}"))
            .or_else(|| self.recipient.clone())
            .unwrap_or_default()
    }

    pub fn preview(&self) -> String {
        let first = self
            .text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        first.chars().take(80).collect()
    }
}

/// Exactly one of `recipient_id` / `channel_id` is set.
#[derive(Clone, Copy, Debug)]
pub struct NewMessage<'a> {
    pub id: &'a str,
    pub sender_id: &'a str,
    pub recipient_id: Option<&'a str>,
    pub channel_id: Option<&'a str>,
    pub text: &'a str,
    pub reply_to: Option<&'a str>,
    pub created_at: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentMeta {
    pub id: String,
    pub filename: String,
    pub size: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub message_id: String,
    pub filename: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelSummary {
    pub name: String,
    pub topic: Option<String>,
    pub members: i64,
    pub messages: i64,
}

/// The indexed column one range of the owner feed walks (`messages_by_sender`,
/// `messages_by_recipient`, `messages_by_channel`, each with `commit_seq` second).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedBy {
    Sender,
    Recipient,
    Channel,
}

/// Whose agent a feed row has on its other side: one of the owner's, another owner's, or anyone's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Party {
    Any,
    Own,
    Other,
}

/// The channel posts one feed range keeps.
#[derive(Clone, Debug)]
pub enum FeedPosts {
    /// A sender range: the sender's posts in these channels (by id).
    In(Vec<String>),
    /// A channel range: posts whose sender is on this side.
    By(Party),
}

/// One index range of `owner.feed`: the messages of one sender, DM recipient or channel,
/// narrowed to the DMs and channel posts it keeps.
#[derive(Clone, Debug)]
pub struct FeedRange {
    pub by: FeedBy,
    pub id: String,
    /// The DMs a sender or recipient range keeps, by the party at the other end.
    pub dms: Option<Party>,
    pub posts: Option<FeedPosts>,
}

/// An agent of an owner in a channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Membership {
    pub agent_id: String,
    /// The agent's canonical name.
    pub agent: String,
    pub channel_id: String,
    pub channel: String,
}

/// [`Tx::owner_problem_seqs`] for either store (`ph(n)` writes parameter n: 1 the owner id, 2
/// `after`, 3 `before`).
pub(crate) fn problem_seqs_sql(ph: impl Fn(usize) -> String) -> String {
    let (owner, after, before) = (ph(1), ph(2), ph(3));
    format!(
        "SELECT DISTINCT p.commit_seq FROM notifications n
         JOIN messages p ON p.message_id = n.message_id
         JOIN agents ps ON ps.agent_id = p.sender_agent_id
         LEFT JOIN agents pr ON pr.agent_id = p.recipient_agent_id
         JOIN agents na ON na.agent_id = n.recipient_agent_id
         WHERE (n.status IN ('held', 'denied', 'refused', 'gone')
                OR (n.status = 'pending' AND EXISTS (SELECT 1 FROM attempts t WHERE t.notification_id = n.notification_id)))
           AND p.commit_seq > {after} AND p.commit_seq < {before}
           AND (ps.owner_id = {owner} OR na.owner_id = {owner})
           -- read wins over every delivery state (recipient_state): a read DM, or a channel the
           -- recipient has read past, is never a problem; nor is a human's pending one (unread)
           AND NOT EXISTS (SELECT 1 FROM dm_read dr WHERE dr.message_id = n.message_id AND dr.agent_id = n.recipient_agent_id)
           AND NOT EXISTS (SELECT 1 FROM memberships rm WHERE rm.channel_id = p.channel_id
                           AND rm.agent_id = n.recipient_agent_id AND rm.read_seq >= p.commit_seq)
           AND NOT (n.status = 'pending' AND COALESCE(na.address_kind, '') = 'human')
           AND ((p.channel_id IS NULL AND (ps.owner_id = {owner} OR pr.owner_id = {owner}))
                OR (p.channel_id IS NOT NULL AND EXISTS (SELECT 1 FROM memberships x JOIN agents o ON o.agent_id = x.agent_id
                                                         WHERE x.channel_id = p.channel_id AND o.owner_id = {owner})))
         ORDER BY p.commit_seq DESC"
    )
}

/// Whether the owner (`owner`, a placeholder) can read message `m` (an alias of `messages`): a DM
/// with an own party, or a post in a channel with an own member (the `owned` clause).
fn owner_reads(m: &str, owner: &str) -> String {
    format!(
        "(({m}.channel_id IS NULL AND EXISTS (SELECT 1 FROM agents oa WHERE oa.owner_id = {owner}
              AND (oa.agent_id = {m}.sender_agent_id OR oa.agent_id = {m}.recipient_agent_id)))
          OR ({m}.channel_id IS NOT NULL AND EXISTS (SELECT 1 FROM memberships ox JOIN agents oo ON oo.agent_id = ox.agent_id
              WHERE ox.channel_id = {m}.channel_id AND oo.owner_id = {owner})))"
    )
}

/// [`Tx::owner_thread_up`] for either store (1 the owner id, 2 the message id).
pub(crate) fn thread_up_sql(ph: impl Fn(usize) -> String) -> String {
    let (owner, id) = (ph(1), ph(2));
    let reads = owner_reads("p", &owner);
    format!(
        "WITH RECURSIVE up(seq, id, parent, depth) AS (
             SELECT commit_seq, message_id, reply_to, 0 FROM messages WHERE message_id = {id}
             UNION ALL
             SELECT p.commit_seq, p.message_id, p.reply_to, up.depth + 1 FROM messages p JOIN up ON p.message_id = up.parent
             WHERE {reads})
         SELECT seq, id, parent FROM up ORDER BY depth"
    )
}

/// [`Tx::owner_thread_down`] for either store (1 the owner id, 2 the top's id, 3 `after`, 4 the
/// limit). The visibility test is inside the recursive step, so the walk never passes through a
/// message the owner cannot read.
pub(crate) fn thread_down_sql(ph: impl Fn(usize) -> String) -> String {
    let (owner, top, after, limit) = (ph(1), ph(2), ph(3), ph(4));
    let reads = owner_reads("c", &owner);
    format!(
        "WITH RECURSIVE sub(seq, id) AS (
             SELECT commit_seq, message_id FROM messages WHERE message_id = {top}
             UNION ALL
             SELECT c.commit_seq, c.message_id FROM messages c JOIN sub ON c.reply_to = sub.id WHERE {reads})
         SELECT seq FROM sub WHERE seq > {after} ORDER BY seq LIMIT {limit}"
    )
}

/// A parameter of [`feed_seqs_sql`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedArg {
    Int(i64),
    Text(String),
}

/// The seqs of the newest messages over `ranges` with `after < seq < before` (`oldest_first`: the
/// oldest), at most `limit`, in one statement for either store (`ph(n)` writes parameter n), with its parameters in order (the
/// owner id only when a range names a side, so every parameter is used). Each range walks its
/// index newest first and stops at `limit`; UNION merges them without duplicates (a DM between
/// two own agents sits in a sender and a recipient range). None when no range keeps anything.
pub(crate) fn feed_seqs_sql(
    owner_id: i64,
    ranges: &[FeedRange],
    after: i64,
    before: i64,
    limit: i64,
    oldest_first: bool,
    ph: impl Fn(usize) -> String,
) -> Option<(String, Vec<FeedArg>)> {
    let order = if oldest_first { "ASC" } else { "DESC" };
    let mut args = vec![
        FeedArg::Int(after),
        FeedArg::Int(before),
        FeedArg::Int(limit),
    ];
    let (after, before, limit) = (ph(1), ph(2), ph(3));
    let mut arg = |a: FeedArg| {
        if let Some(n) = args.iter().position(|x| *x == a) {
            return ph(n + 1);
        }
        args.push(a);
        ph(args.len())
    };
    let sided = |p: Option<Party>| matches!(p, Some(Party::Own | Party::Other));
    let names_a_side = ranges
        .iter()
        .any(|r| sided(r.dms) || matches!(r.posts, Some(FeedPosts::By(p)) if sided(Some(p))));
    let own = if names_a_side {
        format!(
            "(SELECT agent_id FROM agents WHERE owner_id = {})",
            arg(FeedArg::Int(owner_id))
        )
    } else {
        String::new()
    };
    let side = |column: &str, p: Party| match p {
        Party::Any => None,
        Party::Own => Some(format!("{column} IN {own}")),
        Party::Other => Some(format!("{column} NOT IN {own}")),
    };
    let mut terms = Vec::new();
    for r in ranges {
        let mut keep = Vec::new();
        // A recipient range is DMs only (a DM recipient is never set on a channel post); naming
        // `channel_id IS NULL` there would offer SQLite messages_by_channel, every DM on the board.
        match (r.dms, r.by) {
            (Some(p), FeedBy::Recipient) => {
                keep.push(side("sender_agent_id", p).unwrap_or_else(|| "1 = 1".into()))
            }
            (Some(p), _) => keep.push(
                std::iter::once("channel_id IS NULL".to_string())
                    .chain(side("recipient_agent_id", p))
                    .collect::<Vec<_>>()
                    .join(" AND "),
            ),
            (None, _) => {}
        }
        match &r.posts {
            Some(FeedPosts::In(ids)) if !ids.is_empty() => {
                let list: Vec<String> = ids.iter().map(|c| arg(FeedArg::Text(c.clone()))).collect();
                keep.push(format!("channel_id IN ({})", list.join(", ")));
            }
            Some(FeedPosts::By(p)) => {
                keep.push(side("sender_agent_id", *p).unwrap_or_else(|| "1 = 1".into()))
            }
            _ => {}
        }
        if keep.is_empty() {
            continue;
        }
        let column = match r.by {
            FeedBy::Sender => "sender_agent_id",
            FeedBy::Recipient => "recipient_agent_id",
            FeedBy::Channel => "channel_id",
        };
        let id = arg(FeedArg::Text(r.id.clone()));
        terms.push(format!(
            "SELECT commit_seq FROM (SELECT commit_seq FROM messages WHERE {column} = {id} AND commit_seq > {after}
                 AND commit_seq < {before} AND ({keep}) ORDER BY commit_seq {order} LIMIT {limit}) AS r{n}",
            keep = keep.join(" OR "),
            n = terms.len()
        ));
    }
    if terms.is_empty() {
        return None;
    }
    // SQLite caps one compound SELECT at 500 terms: union them in groups.
    let groups: Vec<String> = terms
        .chunks(100)
        .enumerate()
        .map(|(n, g)| format!("SELECT commit_seq FROM ({}) AS g{n}", g.join(" UNION ")))
        .collect();
    let sql = format!(
        "SELECT commit_seq FROM ({}) AS u ORDER BY commit_seq {order} LIMIT {limit}",
        groups.join(" UNION ")
    );
    Some((sql, args))
}

/// Which messages a search scans, on top of what the caller may see.
#[derive(Clone, Copy, Debug)]
pub enum SearchScope<'a> {
    All,
    /// One channel, by normalized name.
    Channel(&'a str),
    /// DMs with one partner, by agent id.
    Partner(&'a str),
}

#[derive(Clone, Copy, Debug)]
pub struct NewNotification<'a> {
    pub id: &'a str,
    pub message_id: &'a str,
    pub recipient_id: &'a str,
    /// dm | mention | post
    pub kind: &'a str,
    pub binding_version: i64,
    pub next_attempt_at: i64,
}

/// The bridge instance (and host) of the attempts the server's Slack worker makes.
pub use conde_remote::SLACK_INSTANCE;

/// A user as human paging sees it: the sign-in email, the Slack member id and where it came
/// from (`env`, `lookup`, `admin`), and whether the human takes "work done" pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserSlack {
    pub user_id: i64,
    pub name: String,
    pub email: Option<String>,
    pub slack_member_id: Option<String>,
    pub slack_source: Option<String>,
    pub done_pages: bool,
}

/// A page the Slack worker may send: its notification, and the owner of the human it is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlackDue {
    pub id: String,
    pub message_id: String,
    pub recipient_id: String,
    pub owner_id: i64,
    /// The owner's user name, lower-cased.
    pub owner: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueNotification {
    pub id: String,
    pub message_id: String,
    pub recipient_id: String,
    pub kind: String,
}

/// A notification as tests and diagnostics see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationRow {
    pub id: String,
    pub message_id: String,
    pub recipient_id: String,
    pub recipient_name: String,
    pub kind: String,
    pub status: String,
    pub next_attempt_at: i64,
}

/// An attempt as tests and diagnostics see it, oldest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptRow {
    pub id: String,
    pub notification_id: String,
    pub bridge_instance: String,
    pub target_binding_version: i64,
    pub last_event_seq: i64,
    pub status: String,
    pub reason: Option<String>,
}

/// A DM's notification status with its latest attempt's outcome, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmDelivery {
    pub status: String,
    pub last_attempt: Option<String>,
    pub reason: Option<String>,
}

/// One DM conversation of one of an owner's agents, for the web UI's rail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmThread {
    /// The owner's agent and its canonical name.
    pub agent_id: String,
    pub agent: String,
    pub partner_id: String,
    /// The partner's canonical name.
    pub partner: String,
    pub last_seq: i64,
    pub last_at: String,
    /// DMs from the partner the agent has not read.
    pub unread: i64,
}

/// A channel one of an owner's agents belongs to, for the web UI's rail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelThread {
    /// The owner's agent and its canonical name.
    pub agent_id: String,
    pub agent: String,
    pub name: String,
    pub topic: Option<String>,
    /// 0 for an empty channel.
    pub last_seq: i64,
    pub last_at: Option<String>,
    /// Posts by others past the agent's read position.
    pub unread: i64,
    /// The agent's notify setting in the channel (`mentions` or `all`).
    pub notify: String,
}

/// One notification of a message with its latest attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub recipient_id: String,
    /// The recipient's canonical name.
    pub recipient: String,
    /// dm | mention | post
    pub kind: String,
    pub status: String,
    /// Unix milliseconds of the next attempt (meaningful while pending).
    pub next_attempt_at: i64,
    pub attempts: i64,
    pub last_status: Option<String>,
    pub last_reason: Option<String>,
}

/// A host's bridge as the fleet view sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostBridge {
    pub host: String,
    pub owner: String,
    /// The latest heartbeat of the host's active bridge instance.
    pub heartbeat: Option<String>,
    /// The latest activity of any of the host's bridge instances.
    pub last_seen: Option<String>,
}

/// A person's agent machine (`machines`, one per user); times are ISO text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineRow {
    pub user_id: i64,
    /// `vm-agent-<owner>`: the VM, the host and the deployment name (an adopted host keeps its own).
    pub host_id: String,
    /// The owner's Entra object id, the template's `ownerObjectId`.
    pub owner_object_id: String,
    pub vm_size: String,
    /// When the deployment PUT was accepted; None while it was never issued.
    pub requested_at: Option<String>,
    /// The named deployment's `provisioningState` as last read, and when it was read.
    pub deploy_state: Option<String>,
    pub deploy_checked_at: Option<String>,
    /// The PUT's or the deployment's terminal error.
    pub deploy_error: Option<String>,
    pub principal_id: Option<String>,
    pub minted_at: Option<String>,
    /// The startup exchange: the board's probe DM to the agent, and when its reply arrived.
    pub probe_id: Option<String>,
    pub ready_at: Option<String>,
    pub session_online_at: Option<String>,
    /// JSON of the last reported sign-in flows (`{"claude":"expired",...}`).
    pub sign_in: Option<String>,
    pub deleting_at: Option<String>,
    pub delete_error: Option<String>,
    /// The one live sign-in relay (`relay_state` `starting`, `url`, `waiting`, `done`, `failed`
    /// or `cancelled`), its helper's URL, user code and expiry, its failure, and its last change.
    pub relay_id: Option<String>,
    pub relay_flow: Option<String>,
    pub relay_state: Option<String>,
    pub relay_url: Option<String>,
    pub relay_user_code: Option<String>,
    pub relay_expires_at: Option<String>,
    pub relay_reason: Option<String>,
    pub relay_at: Option<String>,
    /// The relay command not yet sent to the bridge (`start`, `code`, `cancel`); the pasted code
    /// beside it is read only by [`Tx::machine_commands`].
    pub pending_action: Option<String>,
}

/// The host's unsent relay command ([`Tx::machine_commands`]), with the relay's last change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayCommand {
    pub relay: conde_remote::Relay,
    pub relay_at: Option<String>,
}

/// What a relay event writes ([`Tx::machine_relay_update`]).
#[derive(Clone, Debug, Default)]
pub struct RelayUpdate<'a> {
    pub relay_id: &'a str,
    /// `url`, `waiting`, `done` or `failed`.
    pub state: &'a str,
    pub url: Option<&'a str>,
    pub user_code: Option<&'a str>,
    pub expires_at: Option<&'a str>,
    pub reason: Option<&'a str>,
}

/// A new machine record ([`Tx::machine_request`]); `minted_at` is set for an adopted host.
#[derive(Clone, Debug)]
pub struct NewMachine<'a> {
    pub user_id: i64,
    pub host_id: &'a str,
    pub owner_object_id: &'a str,
    pub vm_size: &'a str,
    pub minted_at: Option<&'a str>,
}

/// The deployment columns of a machine record, written together ([`Tx::machine_set_deploy`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MachineDeploy {
    pub requested_at: Option<String>,
    pub deploy_state: Option<String>,
    pub deploy_checked_at: Option<String>,
    pub deploy_error: Option<String>,
}

/// A live harness endpoint as the host's bridge last reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointRow {
    pub host: String,
    pub kind: String,
    pub target: String,
    pub seen_at: String,
}

/// Delivery health of one recipient agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentHealth {
    pub agent_id: String,
    /// Notifications held at the recipient for approval.
    pub held: i64,
    /// Notifications still pending or dispatching for a message older than the cutoff.
    pub stuck: i64,
    /// When the newest attempt reached the recipient (delivered; accepted for Codex and Antigravity); None when
    /// none did, or when the ones that did carry no time (recorded before `settled_at` existed
    /// or by an older server during a roll).
    pub last_reached: Option<String>,
    /// Whether any attempt ever reached the recipient, whatever its recorded time.
    pub reached: bool,
}

/// A host credential as the admin lists it (the digest, never the key).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialRow {
    pub digest: String,
    pub user: String,
    pub host: String,
    pub label: Option<String>,
    pub created_at: Option<String>,
    pub revoked_at: Option<String>,
}

/// A user as browser sign-in and the admin API see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserRow {
    pub user_id: i64,
    pub name: String,
    pub disabled: bool,
    /// Whether any sign-in identity is bound to the user.
    pub bound: bool,
    /// The sign-in email (the invite's, or the one sign-in reported).
    pub email: Option<String>,
    /// The workspace admin role (set with the admin key).
    pub admin: bool,
}

/// A browser session (unix seconds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSessionRow {
    pub user_id: i64,
    pub user_name: String,
    pub display: String,
    pub csrf: String,
    pub created_at: i64,
    pub last_seen: i64,
}

/// A remote MCP grant: one hosted client's consented access for a user (unix seconds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpGrantRow {
    pub grant_id: String,
    pub user_id: i64,
    pub client_id: String,
    pub client_host: String,
    pub client_name: Option<String>,
    /// The resource (MCP endpoint URL) the grant was consented for: its tokens' audience.
    pub resource: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
}

/// A one-time authorization code, keyed by its digest (unix seconds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpCodeRow {
    pub user_id: i64,
    pub client_id: String,
    pub client_name: Option<String>,
    pub redirect_uri: String,
    pub challenge: String,
    pub resource: String,
    pub created_at: i64,
}

/// One refresh token of a grant's family; `consumed_at` is set when it was rotated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpRefreshRow {
    pub grant_id: String,
    pub issued_at: i64,
    pub expires_at: i64,
    pub consumed_at: Option<i64>,
}

/// An attempt a new bridge instance or a rebind outdated, with what its notification is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleAttempt {
    pub attempt_id: String,
    /// 'bridge instance gone' or 'recipient rebound'.
    pub reason: String,
    pub notification_id: String,
    pub message_id: String,
    pub recipient_id: String,
}

/// An attempt still open on a bridge instance, as it is offered again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenAttempt {
    pub attempt_id: String,
    pub notification_id: String,
    pub address: String,
    pub text: String,
    pub recipient: String,
    pub message_id: String,
    pub binding_version: i64,
    /// The notification's kind: dm | mention | post.
    pub kind: String,
    pub recipient_id: String,
}

/// One message that relates an agent bound on a host to an agent of another owner (the
/// migration preview's evidence, DESIGN-v2.md §9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceRow {
    pub agent_id: String,
    /// dm | channel
    pub via: String,
    /// The other owner's agent (`owner/name`) for a DM, `#channel` for a channel post.
    pub with: String,
    pub created_at: String,
    /// The board created no notification for the message and it is dated before a notified
    /// message committed earlier: written by `conde import` (kond's dates), not sent here.
    pub imported: bool,
}

/// What an owner already has on the board, for `conde import`'s idempotency.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportState {
    pub user_id: Option<i64>,
    /// name -> (address, pin) of the owner's agents.
    pub agents: HashMap<String, (Option<String>, Option<String>)>,
    pub channels: HashSet<String>,
    pub messages: HashSet<String>,
    /// (message id, filename)
    pub attachments: HashSet<(String, String)>,
    /// (channel name, agent name) of the owner's agents.
    pub memberships: HashSet<(String, String)>,
    /// (message id, agent name) of the owner's agents.
    pub dm_read: HashSet<(String, String)>,
    /// (message id, agent name, emoji) of the owner's agents.
    pub reactions: HashSet<(String, String, String)>,
}

/// An agent row as `conde import` writes it, binding and profile included.
#[derive(Clone, Copy, Debug)]
pub struct ImportedAgent<'a> {
    pub id: &'a str,
    pub owner_id: i64,
    pub name: &'a str,
    pub display: Option<&'a str>,
    pub address: Option<&'a Address>,
    pub binding_version: i64,
    pub pinned: Option<&'a str>,
}

/// One transaction. Every query the dispatcher, the ops and the importer run
/// is a method here; dialect differences (upserts, GREATEST/MAX, booleans,
/// BLOB/bytea, NULL ordering, insertion order) stay inside the backends.
pub trait Tx {
    fn commit(self: Box<Self>) -> StoreResult<()>;

    // principals and credentials
    /// The user's id, creating the user on first sight.
    fn ensure_user(&self, name: &str) -> StoreResult<i64>;
    /// The id of the user owning `host`, recording `user_id` as owner on first sight.
    fn ensure_host(&self, host: &str, user_id: i64) -> StoreResult<i64>;
    fn user_id(&self, name: &str) -> StoreResult<Option<i64>>;
    /// (user id, user name) owning `host`.
    fn host_owner(&self, host: &str) -> StoreResult<Option<(i64, String)>>;
    fn insert_credential(
        &self,
        digest: &str,
        user_id: i64,
        host: &str,
        label: &str,
        created_at: &str,
    ) -> StoreResult<()>;
    /// Every credential, oldest first (undated first), then by host.
    fn credentials(&self) -> StoreResult<Vec<CredentialRow>>;
    /// Revokes the live credential(s) whose digest starts with `key_id`; returns how many.
    /// The hosts are announced as revoked on commit.
    fn revoke_credential(&self, key_id: &str, at: &str) -> StoreResult<u64>;
    /// Revokes every live credential of `host`, announced on commit; returns how many.
    fn revoke_host_credentials(&self, host: &str, at: &str) -> StoreResult<u64>;
    /// The host's latest bridge activity.
    fn host_last_seen(&self, host: &str) -> StoreResult<Option<String>>;
    /// Whether the host migrated to v2 (`hosts.mailbox_only`); false for an unknown host.
    fn host_mailbox_only(&self, host: &str) -> StoreResult<bool>;
    fn set_host_mailbox_only(&self, host: &str) -> StoreResult<()>;
    /// The cross-owner message relationships of `owner_id`'s agents bound on `host`: every DM
    /// with an agent of another owner, and every channel post by the agent in a channel where
    /// an agent of another owner posted or is a member. By agent, then message order.
    fn host_evidence(&self, owner_id: i64, host: &str) -> StoreResult<Vec<EvidenceRow>>;

    // users, sign-in identities and browser sign-in (times in unix seconds)
    fn user_by_identity(&self, issuer: &str, subject: &str) -> StoreResult<Option<UserRow>>;
    fn user_by_name(&self, name: &str) -> StoreResult<Option<UserRow>>;
    fn user_by_id(&self, user_id: i64) -> StoreResult<Option<UserRow>>;
    /// The users whose email is `email`, compared ASCII case-insensitively; by user id.
    fn users_by_email(&self, email: &str) -> StoreResult<Vec<UserRow>>;
    /// Every user, by name.
    fn users(&self) -> StoreResult<Vec<UserRow>>;
    /// The issuers the user holds an identity of, sorted.
    fn identity_issuers(&self, user_id: i64) -> StoreResult<Vec<String>>;
    /// Binds (issuer, subject) to the user, with the display-only profile; a user holds at most
    /// one identity per issuer.
    fn bind_identity(
        &self,
        user_id: i64,
        issuer: &str,
        subject: &str,
        display: Option<&str>,
        upn: Option<&str>,
    ) -> StoreResult<()>;
    fn set_identity_profile(
        &self,
        issuer: &str,
        subject: &str,
        display: Option<&str>,
        upn: Option<&str>,
    ) -> StoreResult<()>;
    /// Sets the user's disabled flag; returns the user's hosts. Disabling also deletes the
    /// user's browser sessions and announces the hosts as revoked on commit.
    fn set_user_disabled(&self, user_id: i64, disabled: bool) -> StoreResult<Vec<String>>;
    fn set_user_admin(&self, user_id: i64, admin: bool) -> StoreResult<()>;
    /// Records the user's first host enrollment at `at` unless one is recorded; whether this
    /// call recorded it (the welcome runs then, once per user).
    fn mark_user_arrived(&self, user_id: i64, at: &str) -> StoreResult<bool>;
    /// A workspace setting the admin set (`settings`), by key.
    fn setting(&self, key: &str) -> StoreResult<Option<String>>;
    fn set_setting(&self, key: &str, value: &str) -> StoreResult<()>;
    fn insert_web_session(&self, id_digest: &str, s: &WebSessionRow) -> StoreResult<()>;
    fn web_session(&self, id_digest: &str) -> StoreResult<Option<WebSessionRow>>;
    fn touch_web_session(&self, id_digest: &str, at: i64) -> StoreResult<()>;
    fn delete_web_session(&self, id_digest: &str) -> StoreResult<()>;
    /// Stores a one-time record (login transaction, CLI code, key display) under its digest.
    fn put_web_token(
        &self,
        kind: &str,
        digest: &str,
        payload: &str,
        created_at: i64,
    ) -> StoreResult<()>;
    /// Returns and deletes a one-time record as (payload, created_at).
    fn take_web_token(&self, kind: &str, digest: &str) -> StoreResult<Option<(String, i64)>>;
    /// Stores a record under its digest, replacing one stored there.
    fn replace_web_token(
        &self,
        kind: &str,
        digest: &str,
        payload: &str,
        created_at: i64,
    ) -> StoreResult<()>;
    /// A stored record as (payload, created_at), left in place.
    fn web_token(&self, kind: &str, digest: &str) -> StoreResult<Option<(String, i64)>>;
    /// Deletes expired sessions and one-time records (`ttls` per kind, seconds).
    fn purge_web(
        &self,
        now: i64,
        session_idle: i64,
        session_max: i64,
        ttls: &[(&str, i64)],
    ) -> StoreResult<()>;
    /// (user id, host) of a live credential with this digest whose user is not disabled.
    fn authenticate(&self, digest: &str) -> StoreResult<Option<(i64, String)>> {
        Ok(self
            .live_credential(digest)?
            .filter(|(_, _, disabled)| !disabled)
            .map(|(user_id, host, _)| (user_id, host)))
    }
    /// (user id, host, whether the user is disabled) of an unrevoked credential with this digest.
    fn live_credential(&self, digest: &str) -> StoreResult<Option<(i64, String, bool)>>;

    // human paging
    /// Every user's paging fields, by user id.
    fn users_slack(&self) -> StoreResult<Vec<UserSlack>>;
    fn user_slack(&self, user_id: i64) -> StoreResult<Option<UserSlack>>;
    /// The sign-in email (`preferred_username`, else the `email` claim when that is no address).
    fn set_user_email(&self, user_id: i64, email: Option<&str>) -> StoreResult<()>;
    /// (realm account id, invite correlation value) an invite recorded for the user (password
    /// workspaces); both None for an unknown user.
    fn user_keycloak(&self, user_id: i64) -> StoreResult<(Option<String>, Option<String>)>;
    /// Stores `candidate` as the user's invite correlation value unless one, or an account id,
    /// is stored already; whether it was stored.
    fn claim_user_keycloak_invite(&self, user_id: i64, candidate: &str) -> StoreResult<bool>;
    /// Records the realm account id when the stored correlation value is `invite` and no id is
    /// recorded yet; whether it was recorded.
    fn record_user_keycloak_id(&self, user_id: i64, invite: &str, id: &str) -> StoreResult<bool>;
    /// Forgets the realm account id and the invite correlation value; whether either was stored.
    fn clear_user_keycloak(&self, user_id: i64) -> StoreResult<bool>;
    /// Fills every NULL email from the user's Entra identity by the sign-in rule
    /// (`preferred_username`, the tenant-controlled UPN, when it holds an `@`; another issuer's
    /// is unverified); a stored email is never replaced. The number filled.
    fn backfill_emails(&self) -> StoreResult<u64>;
    /// The Slack member id and its source (`env`, `lookup`, `admin`).
    fn set_user_slack(&self, user_id: i64, member_id: &str, source: &str) -> StoreResult<()>;
    fn set_done_pages(&self, user_id: i64, on: bool) -> StoreResult<()>;

    // idempotency
    /// (request_hash, result_json) stored for this key.
    fn idempotency_get(
        &self,
        actor_id: &str,
        op: &str,
        key: &str,
    ) -> StoreResult<Option<(String, String)>>;
    fn idempotency_put(
        &self,
        actor_id: &str,
        op: &str,
        key: &str,
        request_hash: &str,
        result_json: &str,
        created_at: &str,
    ) -> StoreResult<()>;

    // agents
    fn agent_by_id(&self, id: &str) -> StoreResult<Option<Agent>>;
    fn agent_by_name(&self, owner_id: i64, name: &str) -> StoreResult<Option<Agent>>;
    /// The owner's agents bound to `address`, by name.
    fn agents_at_address(&self, owner_id: i64, address: &Address) -> StoreResult<Vec<Agent>>;
    /// Every bound agent, by owner then name.
    fn bound_agents(&self) -> StoreResult<Vec<Agent>>;
    /// Marks an unbound agent retired at `at`; false when it is bound (nothing changes).
    fn retire_agent(&self, agent_id: &str, at: &str) -> StoreResult<bool>;
    /// Every agent bound on `host`, by owner then name.
    fn agents_on_host(&self, host: &str) -> StoreResult<Vec<Agent>>;
    fn insert_agent(&self, id: &str, owner_id: i64, name: &str) -> StoreResult<()>;
    /// Rebinds (or unbinds) and bumps binding_version; the old and the new host are woken
    /// on commit (a moved mailbox changes both hosts' routes), and both hosts' route
    /// revision is bumped in the same transaction.
    fn set_binding(&self, agent_id: &str, address: Option<&Address>) -> StoreResult<()>;
    /// The host's route revision (`hosts.route_revision`): bumped by every binding change
    /// that touches the host, so a routes snapshot carries the causal point it was read at.
    fn route_revision(&self, host: &str) -> StoreResult<u64>;
    fn set_pin(&self, agent_id: &str, pinned: Option<&str>) -> StoreResult<()>;
    fn set_display(&self, agent_id: &str, display: Option<&str>) -> StoreResult<()>;
    fn set_actor_kind(&self, agent_id: &str, kind: &str) -> StoreResult<()>;
    /// Gives the agent a new name in place: id, binding and every reference stay.
    fn rename_agent(&self, agent_id: &str, name: &str) -> StoreResult<()>;

    // channels
    fn channel_by_name(&self, name: &str) -> StoreResult<Option<Channel>>;
    /// The channel's id alone: readable on every schema version (import preflight).
    fn channel_id_by_name(&self, name: &str) -> StoreResult<Option<String>>;
    fn insert_channel(&self, channel: &Channel) -> StoreResult<()>;
    fn set_channel_topic(&self, channel_id: &str, topic: Option<&str>) -> StoreResult<()>;
    /// Member agent ids, sorted.
    fn channel_member_ids(&self, channel_id: &str) -> StoreResult<Vec<String>>;
    /// The member's read position, or None when not a member.
    fn read_seq(&self, channel_id: &str, agent_id: &str) -> StoreResult<Option<i64>>;
    /// Moves the read position forward only.
    fn advance_cursor(&self, channel_id: &str, agent_id: &str, seq: i64) -> StoreResult<()>;
    /// Highest commit_seq posted in the channel, 0 when empty.
    fn channel_last_seq(&self, channel_id: &str) -> StoreResult<i64>;
    fn insert_membership(&self, channel_id: &str, agent_id: &str, read_seq: i64)
    -> StoreResult<()>;
    fn delete_membership(&self, channel_id: &str, agent_id: &str) -> StoreResult<()>;
    /// The member's notify setting (`mentions` or `all`), or None when not a member.
    fn membership_notify(&self, channel_id: &str, agent_id: &str) -> StoreResult<Option<String>>;
    fn set_membership_notify(
        &self,
        channel_id: &str,
        agent_id: &str,
        notify: &str,
    ) -> StoreResult<()>;
    /// Ids of the members whose notify setting is `all`, sorted.
    fn channel_notify_all_ids(&self, channel_id: &str) -> StoreResult<Vec<String>>;
    /// Every channel with member and message counts, by name.
    fn channel_summaries(&self) -> StoreResult<Vec<ChannelSummary>>;
    /// (canonical member name, messages behind, notify setting), by name.
    fn channel_member_status(&self, channel_id: &str) -> StoreResult<Vec<(String, i64, String)>>;
    /// Ids of every message posted in the channel.
    fn channel_message_ids(&self, channel_id: &str) -> StoreResult<Vec<String>>;
    /// Highest commit_seq in the channel among messages with id <= `message_id`, 0 when none.
    fn channel_seq_at(&self, channel_id: &str, message_id: &str) -> StoreResult<i64>;

    // messages
    /// Returns the commit_seq.
    fn insert_message(&self, m: &NewMessage) -> StoreResult<i64>;
    /// Marks a message as a page of `kind` (`blocked` or `done`).
    fn set_message_page(&self, message_id: &str, kind: &str) -> StoreResult<()>;
    /// How many pages the agent sent dated on or after `since` (an ISO time).
    fn pages_since(&self, sender_id: &str, since: &str) -> StoreResult<i64>;
    /// Inserts unless the id exists; true when inserted.
    fn insert_message_if_absent(&self, m: &NewMessage) -> StoreResult<bool>;
    fn insert_attachment(
        &self,
        id: &str,
        message_id: &str,
        filename: &str,
        bytes: &[u8],
    ) -> StoreResult<()>;
    fn message_by_id(&self, id: &str) -> StoreResult<Option<Message>>;
    /// Unread DMs to `agent_id` plus unread channel posts by others, after `after`.
    fn inbox(&self, agent_id: &str, after: i64, limit: i64) -> StoreResult<Vec<Message>>;
    /// Unread messages of one channel the agent is a member of.
    fn unread_in_channel(
        &self,
        channel_id: &str,
        agent_id: &str,
        limit: i64,
    ) -> StoreResult<Vec<Message>>;
    /// Unread DMs plus unread channel messages, own posts included.
    fn unread_all(&self, agent_id: &str, limit: i64) -> StoreResult<Vec<Message>>;
    fn sent_by(&self, agent_id: &str, after: i64, limit: i64) -> StoreResult<Vec<Message>>;
    /// The lowest commit seq of a message dated on or after `day` (`YYYY-MM-DD`, compared with
    /// the first ten characters of `created_at`, which every stored ISO 8601 date shares): where a
    /// time search can start, since no later-dated message has a lower seq. Read through the
    /// `messages_by_day` index (day, seq): the lowest seq of each day from `day` on.
    fn first_seq_from_day(&self, day: &str) -> StoreResult<Option<i64>>;
    /// Messages visible to `agent_id` (own DMs, joined channels) in `scope`,
    /// after `after`, dated on or after `from_day` when given (as [`Tx::first_seq_from_day`]
    /// compares), in commit order; the caller filters and pages.
    fn search_scan(
        &self,
        agent_id: &str,
        after: i64,
        scope: SearchScope,
        from_day: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<Message>>;
    /// The highest commit seq on the board (0 when empty): the end of the primary key, no row
    /// read.
    fn last_seq(&self) -> StoreResult<i64>;
    /// Messages with `after < seq <= upto` in commit order (`newest`: the newest first), visible
    /// to `viewer` (own DMs, joined channels; None: every message), sent or received by `agent`
    /// and in `channel` (a normalized name) when given. Walks the primary key from `after`.
    #[allow(clippy::too_many_arguments)]
    fn feed_scan(
        &self,
        viewer: Option<&str>,
        after: i64,
        upto: i64,
        agent: Option<&str>,
        channel: Option<&str>,
        newest: bool,
        limit: i64,
    ) -> StoreResult<Vec<Message>>;
    fn attachment_list(&self, message_id: &str) -> StoreResult<Vec<AttachmentMeta>>;
    fn attachment(&self, id: &str) -> StoreResult<Option<Attachment>>;
    /// (recorded size, stored byte length) of a message's attachment by filename.
    fn attachment_sizes(&self, message_id: &str, filename: &str)
    -> StoreResult<Option<(i64, i64)>>;
    /// Present reactions as (emoji, canonical reactor), by emoji then reactor.
    fn reactions(&self, message_id: &str) -> StoreResult<Vec<(String, String)>>;
    fn set_reaction(
        &self,
        message_id: &str,
        actor_id: &str,
        emoji: &str,
        present: bool,
    ) -> StoreResult<()>;
    /// Inserts unless the (message, actor, emoji) row exists; true when inserted.
    fn insert_reaction_if_absent(
        &self,
        message_id: &str,
        actor_id: &str,
        emoji: &str,
        present: bool,
    ) -> StoreResult<bool>;
    /// Records the first read only; true when this call recorded it.
    fn mark_dm_read(&self, message_id: &str, agent_id: &str, at: &str) -> StoreResult<bool>;
    fn dm_read_at(&self, message_id: &str, agent_id: &str) -> StoreResult<Option<String>>;
    /// (members other than `except_agent` read past `seq`, members other than `except_agent`).
    fn channel_read_count(
        &self,
        channel_id: &str,
        except_agent: &str,
        seq: i64,
    ) -> StoreResult<(i64, i64)>;
    fn message_count(&self) -> StoreResult<i64>;

    // notifications and attempts
    /// Inserts a pending notification; an existing id is left untouched.
    fn insert_notification(&self, n: &NewNotification) -> StoreResult<()>;
    /// Pending notifications due at `now` whose recipient is bound on `host`, by due time then
    /// insertion order. A Claude, Antigravity or mailbox recipient counts only while it is a live
    /// endpoint.
    fn due_notifications(
        &self,
        now: i64,
        host: &str,
        limit: i64,
    ) -> StoreResult<Vec<DueNotification>>;
    /// The Slack worker's candidates: the dm notifications of pages to humans whose owner has a
    /// Slack member id, pending or badged (a bridge only badges a human), created in [since, now],
    /// unread by their human, and whose message has no [`SLACK_INSTANCE`] attempt that is final
    /// (delivered, refused, dropped) or not yet due (`not_before` after `now`). By insertion order.
    fn slack_due(&self, now: i64, since: i64, limit: i64) -> StoreResult<Vec<SlackDue>>;
    /// Pages to humans whose owner has no Slack member id yet, created in [since, now] and unread:
    /// (owner id, the newest such page's message id), one row per owner.
    fn slack_waiting(&self, now: i64, since: i64) -> StoreResult<Vec<(i64, String)>>;
    /// The latest [`SLACK_INSTANCE`] attempt on the message's notifications as (status, reason).
    fn slack_attempt(&self, message_id: &str) -> StoreResult<Option<(String, Option<String>)>>;
    /// Abandons the [`SLACK_INSTANCE`] attempts still dispatching on `owner`'s notifications of the
    /// message (their lease ran out); the number abandoned.
    fn slack_abandon(&self, message_id: &str, owner: &str, at: &str) -> StoreResult<u64>;
    /// The Slack worker's time mark of an attempt: lease end while dispatching, retry time after a failure.
    fn set_attempt_not_before(&self, id: &str, not_before: i64) -> StoreResult<()>;
    fn attempt_not_before(&self, id: &str) -> StoreResult<Option<i64>>;
    fn set_notification_status(&self, id: &str, status: &str) -> StoreResult<()>;
    /// Settles the recipient's notification of the message as read while it is still open
    /// (pending, dispatching, notified, held); true when one was.
    fn settle_read(&self, message_id: &str, recipient_id: &str) -> StoreResult<bool>;
    /// The same for every message of the channel up to `cursor` (the recipient's read cursor
    /// there); the number settled.
    fn settle_read_in_channel(
        &self,
        channel_id: &str,
        recipient_id: &str,
        cursor: i64,
    ) -> StoreResult<u64>;
    /// Makes the backed-off pending notifications of the agents bound to (kind, target) on
    /// `host` due at `now`.
    fn retry_now(&self, host: &str, kind: &str, target: &str, now: i64) -> StoreResult<()>;
    /// The notification's attempts at the recipient's current binding that ended without
    /// reaching it (failed, expired, dropped).
    fn failed_attempts(&self, notification_id: &str) -> StoreResult<i64>;
    /// Deletes the failed bridge attempts among the next `limit` attempts after `after`, by
    /// insertion order; the position to go on from, None at the end.
    fn prune_failed(&self, after: i64, limit: i64) -> StoreResult<Option<i64>>;
    /// Sets the status and, when given, the next attempt time; a notification settled as read stays so.
    fn settle_notification(
        &self,
        id: &str,
        status: &str,
        next_attempt_at: Option<i64>,
    ) -> StoreResult<()>;
    /// The push state of the DM `message_id` to `recipient`. Here and in [`Tx::latest_attempt`],
    /// [`Tx::deliveries`] and [`Tx::agent_health`], [`SLACK_INSTANCE`] attempts do not count: the
    /// Slack copy never changes what the board shows.
    fn dm_delivery(&self, message_id: &str, recipient: &str) -> StoreResult<Option<DmDelivery>>;
    /// Unread channel posts by others as (channel name, count), by name.
    fn unread_badges(&self, agent_id: &str) -> StoreResult<Vec<(String, i64)>>;
    /// A new attempt in status 'dispatching', claimed by `bridge_instance` on `host` with its text.
    fn insert_attempt(
        &self,
        id: &str,
        notification_id: &str,
        bridge_instance: &str,
        target_binding_version: i64,
        host: &str,
        text: &str,
    ) -> StoreResult<()>;
    /// The instance-scoped queries below see attempts of open notifications only (pending,
    /// dispatching, notified, held): an attempt left under a read or delivered one is never
    /// offered, re-held or counted again.
    /// This instance's held attempts as (attempt id, recipient address) for bound recipients.
    fn held_attempts(&self, bridge_instance: &str) -> StoreResult<Vec<(String, String)>>;
    /// Attempts this instance claimed that no outcome settled (dispatching or held), oldest first.
    fn open_attempts(&self, bridge_instance: &str) -> StoreResult<Vec<OpenAttempt>>;
    /// Held or dispatching attempts, and accepted ones whose notification
    /// still stands at 'notified', for recipients on `host` (or unbound), that
    /// another instance owns or that target an older binding. Only attempts of open
    /// notifications (pending, dispatching, notified, held): a read or delivered one keeps its attempts.
    /// The server's Slack sends ([`SLACK_INSTANCE`]) are never a bridge's to abandon.
    fn stale_attempts(&self, bridge_instance: &str, host: &str) -> StoreResult<Vec<StaleAttempt>>;
    /// This instance's holds on Claude, Antigravity or mailbox recipients of `host` whose session or
    /// mailbox is not a live endpoint.
    fn gone_holds(&self, bridge_instance: &str, host: &str) -> StoreResult<Vec<String>>;
    /// The instance's attempts still without a first outcome (status 'dispatching').
    fn count_dispatching(&self, bridge_instance: &str) -> StoreResult<i64>;
    /// (notification id, status) of an attempt.
    fn attempt(&self, id: &str) -> StoreResult<Option<(String, String)>>;
    /// (notification id, message id, recipient agent id) of an attempt.
    fn attempt_target(&self, id: &str) -> StoreResult<Option<(String, String, String)>>;
    /// (target binding version, the recipient's current binding version) of an attempt.
    fn attempt_route(&self, id: &str) -> StoreResult<Option<(i64, i64)>>;
    /// (bridge instance, host, last event seq) of an attempt.
    fn attempt_owner(&self, id: &str) -> StoreResult<Option<(String, Option<String>, i64)>>;
    /// Sets status and reason, and last_event_seq when given.
    /// Sets status and reason, and last_event_seq when given; `at` is when the outcome was recorded.
    fn update_attempt(
        &self,
        id: &str,
        status: &str,
        reason: Option<&str>,
        event_seq: Option<i64>,
        at: &str,
    ) -> StoreResult<()>;
    /// The notification's most recently created bridge attempt.
    fn latest_attempt(&self, notification_id: &str) -> StoreResult<Option<String>>;
    fn notifications(&self) -> StoreResult<Vec<NotificationRow>>;
    fn attempts(&self) -> StoreResult<Vec<AttemptRow>>;

    // bridge instances and endpoints
    /// (host, state) of a bridge instance.
    fn bridge_instance(&self, instance: &str) -> StoreResult<Option<(String, String)>>;
    /// The host's active bridge instances, sorted.
    fn active_bridges(&self, host: &str) -> StoreResult<Vec<String>>;
    /// Makes `instance` the host's one active bridge; returns the instances it fenced.
    fn fence(&self, host: &str, instance: &str, at: &str) -> StoreResult<Vec<String>>;
    /// Fences every active bridge instance of `host` (announced on commit); returns them.
    fn fence_host(&self, host: &str, at: &str) -> StoreResult<Vec<String>>;
    /// Replaces the host's live endpoints with `endpoints` as (kind, target).
    fn replace_endpoints(
        &self,
        host: &str,
        instance: &str,
        endpoints: &[(&str, &str)],
        at: &str,
    ) -> StoreResult<()>;
    fn count_endpoints(&self) -> StoreResult<i64>;

    // web UI: owner-scoped reads (what the owner's own agents can read)
    /// Every agent of the owner, bound or not, by name.
    fn owner_agents(&self, owner_id: i64) -> StoreResult<Vec<Agent>>;
    /// The DM conversations of the owner's agents, one row per (agent, counterpart), newest first.
    fn owner_dm_threads(&self, owner_id: i64) -> StoreResult<Vec<DmThread>>;
    /// The channels the owner's agents belong to, one row per (agent, channel), by agent then name.
    fn owner_channel_threads(&self, owner_id: i64) -> StoreResult<Vec<ChannelThread>>;
    /// DMs between `agent_id` and `partner_id` (either way) before `before`, newest first; none
    /// unless `agent_id` belongs to `owner_id`.
    fn owner_dm_history(
        &self,
        owner_id: i64,
        agent_id: &str,
        partner_id: &str,
        before: i64,
        limit: i64,
    ) -> StoreResult<Vec<Message>>;
    /// A channel's messages before `before`, newest first; none unless one of the owner's
    /// agents is a member.
    fn owner_channel_history(
        &self,
        owner_id: i64,
        channel_id: &str,
        before: i64,
        limit: i64,
    ) -> StoreResult<Vec<Message>>;
    /// The message, when one of the owner's agents sent it, received it as a DM, or is a member
    /// of its channel.
    fn owner_message(&self, owner_id: i64, message_id: &str) -> StoreResult<Option<Message>>;
    /// The message's notifications with their latest attempts, by recipient name.
    fn deliveries(&self, message_id: &str) -> StoreResult<Vec<Delivery>>;
    /// Every host with its owner and bridge activity, by owner then host.
    fn host_bridges(&self) -> StoreResult<Vec<HostBridge>>;
    /// Every endpoint the bridges reported live.
    fn endpoint_rows(&self) -> StoreResult<Vec<EndpointRow>>;
    /// Delivery health of the owner's agents that have notifications; `stuck_before` is an ISO
    /// time: an undelivered notification for an older message counts as stuck.
    fn agent_health(&self, owner_id: i64, stuck_before: &str) -> StoreResult<Vec<AgentHealth>>;
    /// Records a heartbeat of an active bridge instance; false when it is not active.
    fn touch_bridge(&self, instance: &str, at: &str) -> StoreResult<bool>;
    /// Announces a board change ([`topics`]) to the browsers on commit.
    fn announce(&self, topics: u8);
    /// Wakes the bridge connection of `host` on commit (it polls its pending work at once).
    fn wake_host(&self, host: &str);

    // agent machines
    /// The subject of the user's identity of `issuer` (for Entra the `oid`).
    fn identity_subject(&self, user_id: i64, issuer: &str) -> StoreResult<Option<String>>;
    fn machine_of_user(&self, user_id: i64) -> StoreResult<Option<MachineRow>>;
    fn machine_request(&self, m: &NewMachine) -> StoreResult<()>;
    fn machine_set_deploy(&self, user_id: i64, d: &MachineDeploy) -> StoreResult<()>;
    /// Sets `deploy_checked_at = at` while the record is pending (accepted, not minted, no error,
    /// not deleting) and was last checked before `before` (or never); whether it did.
    fn machine_claim_check(&self, user_id: i64, before: &str, at: &str) -> StoreResult<bool>;
    fn machine_set_probe(&self, user_id: i64, probe_id: &str) -> StoreResult<()>;
    /// Sets `ready_at` unless set; whether this call set it.
    fn machine_set_ready(&self, user_id: i64, at: &str) -> StoreResult<bool>;
    fn machine_set_sign_in(&self, user_id: i64, sign_in: Option<&str>) -> StoreResult<()>;
    fn machine_set_session_online(&self, user_id: i64, at: &str) -> StoreResult<()>;
    /// The record of the machine whose host is `host`.
    fn machine_of_host(&self, host: &str) -> StoreResult<Option<MachineRow>>;
    /// Marks the record deleting at `at`, unless it was marked before (that time is kept).
    fn machine_set_deleting(&self, user_id: i64, at: &str) -> StoreResult<()>;
    /// The last removal failure of the record of that host deleting since `deleting_at`; whether
    /// that record was there.
    fn machine_set_delete_error(
        &self,
        user_id: i64,
        host_id: &str,
        deleting_at: &str,
        error: &str,
    ) -> StoreResult<bool>;
    /// Deletes the record of that host deleting since `deleting_at`; whether there was one.
    fn machine_delete(&self, user_id: i64, host_id: &str, deleting_at: &str) -> StoreResult<bool>;
    /// The record whose VM identity is `principal_id`.
    fn machine_by_principal(&self, principal_id: &str) -> StoreResult<Option<MachineRow>>;
    /// The records an enrolment may be waiting for: no principal yet, not minted, no terminal
    /// error, not deleting.
    fn machines_without_principal(&self) -> StoreResult<Vec<MachineRow>>;
    /// Sets the VM identity's object id unless one is set.
    fn machine_set_principal(&self, user_id: i64, principal_id: &str) -> StoreResult<()>;
    /// The minted records without a VM identity, not deleting (hosts joined by hand, adopted).
    fn machines_minted_without_principal(&self) -> StoreResult<Vec<MachineRow>>;
    /// Sets the VM identity's object id on the record `(user_id, host_id, minted_at)` while it is
    /// still that record without one and not deleting; whether it did.
    fn machine_backfill_principal(
        &self,
        user_id: i64,
        host_id: &str,
        minted_at: &str,
        principal_id: &str,
    ) -> StoreResult<bool>;
    /// Sets `minted_at` unless set; whether this call set it (the one mint).
    fn machine_claim_mint(&self, user_id: i64, at: &str) -> StoreResult<bool>;
    /// Replaces the live relay with `relay_id` of `flow` in `starting`, its `start` pending.
    fn machine_relay_start(
        &self,
        user_id: i64,
        relay_id: &str,
        flow: &str,
        at: &str,
    ) -> StoreResult<()>;
    /// Makes `code` the pending command of relay `relay_id` while it is the Claude flow showing
    /// its URL; whether it did.
    fn machine_relay_code(&self, user_id: i64, relay_id: &str, code: &str) -> StoreResult<bool>;
    /// Cancels relay `relay_id` while it is live (`starting`, `url`, `waiting`), its `cancel`
    /// pending and any pending code dropped; whether it did.
    fn machine_relay_cancel(&self, user_id: i64, relay_id: &str, at: &str) -> StoreResult<bool>;
    /// Applies a relay event of `host`'s bridge while `u.relay_id` is the live relay and still
    /// live; a final state drops the pending code. Whether it applied.
    fn machine_relay_update(&self, host: &str, u: &RelayUpdate, at: &str) -> StoreResult<bool>;
    /// The host's unsent relay command, with the pending code.
    fn machine_commands(&self, host: &str) -> StoreResult<Option<RelayCommand>>;
    /// Clears the pending command of `host` only where it still is exactly the one sent (the
    /// relay, the action and the code).
    fn machine_relay_command_sent(
        &self,
        host: &str,
        relay_id: &str,
        action: &str,
        code: Option<&str>,
    ) -> StoreResult<()>;
    /// Marks relay `relay_id` of `host` `failed` with reason `expired` while it is live, its
    /// pending command dropped; whether it did.
    fn machine_relay_expire(&self, host: &str, relay_id: &str, at: &str) -> StoreResult<bool>;
    /// Every channel membership of the owner's agents, by agent then channel name.
    fn owner_memberships(&self, owner_id: i64) -> StoreResult<Vec<Membership>>;
    /// The newest messages over `ranges` (see [`feed_seqs_sql`]) with `after < seq < before`, at
    /// most `limit`, newest first (`oldest_first`: oldest first). The ranges decide what is read;
    /// the caller builds them from what the owner's agents can read.
    fn owner_feed(
        &self,
        owner_id: i64,
        ranges: &[FeedRange],
        after: i64,
        before: i64,
        limit: i64,
        oldest_first: bool,
    ) -> StoreResult<Vec<Message>>;
    /// The seqs of messages with `after < seq < before`, newest first, that the owner's agents can
    /// read and that have a notification in a problem status (held, denied, refused, gone, or
    /// pending after an attempt) for a recipient the owner may judge: any recipient of an own
    /// sender's message, else an own recipient. Read from `notifications_due` (status first), never
    /// a walk of the messages. Read ones are left out here, as `recipient_state` would; the exact
    /// state of the rest is still the caller's to compute.
    fn owner_problem_seqs(&self, owner_id: i64, after: i64, before: i64) -> StoreResult<Vec<i64>>;
    /// The messages with these seqs, newest first.
    fn messages_at(&self, seqs: &[i64]) -> StoreResult<Vec<Message>>;
    /// `id` and its ancestors through `reply_to` while the owner can read each, nearest first:
    /// (seq, id, reply_to). `id` itself is not checked (the caller has).
    fn owner_thread_up(
        &self,
        owner_id: i64,
        id: &str,
    ) -> StoreResult<Vec<(i64, String, Option<String>)>>;
    /// The seqs of `top` and every message under it reached through messages the owner can read,
    /// above `after`, in seq order, at most `limit`.
    fn owner_thread_down(
        &self,
        owner_id: i64,
        top: &str,
        after: i64,
        limit: i64,
    ) -> StoreResult<Vec<i64>>;
    /// Like [`Tx::search_scan`] over what the owner's agents can read (the
    /// [`Tx::owner_message`] rule), after `after`, oldest first.
    fn owner_search_scan(
        &self,
        owner_id: i64,
        after: i64,
        scope: SearchScope,
        from_day: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<Message>>;

    // remote MCP (docs/REMOTE-MCP.md §3)
    fn insert_mcp_code(&self, code_digest: &str, c: &McpCodeRow) -> StoreResult<()>;
    /// Returns and deletes the code.
    fn take_mcp_code(&self, code_digest: &str) -> StoreResult<Option<McpCodeRow>>;
    fn insert_mcp_grant(&self, g: &McpGrantRow) -> StoreResult<()>;
    fn insert_mcp_token(
        &self,
        token_digest: &str,
        grant_id: &str,
        audience: &str,
        expires_at: i64,
    ) -> StoreResult<()>;
    fn insert_mcp_refresh(
        &self,
        digest: &str,
        grant_id: &str,
        issued_at: i64,
        expires_at: i64,
    ) -> StoreResult<()>;
    fn mcp_grant(&self, grant_id: &str) -> StoreResult<Option<McpGrantRow>>;
    /// The access token's (grant_id, audience, expires_at).
    fn mcp_token(&self, token_digest: &str) -> StoreResult<Option<(String, String, i64)>>;
    fn mcp_refresh(&self, digest: &str) -> StoreResult<Option<McpRefreshRow>>;
    /// Marks an unconsumed refresh token consumed; false when it already was (or is unknown).
    fn consume_mcp_refresh(&self, digest: &str, at: i64) -> StoreResult<bool>;
    fn touch_mcp_grant(&self, grant_id: &str, at: i64) -> StoreResult<()>;
    /// Ends a live grant: sets revoked_at and deletes its access and refresh tokens. False when
    /// the grant was not live.
    fn revoke_mcp_grant(&self, grant_id: &str, at: i64) -> StoreResult<bool>;
    /// The authorization code with this digest, while it waits to be redeemed.
    fn mcp_code(&self, code_digest: &str) -> StoreResult<Option<McpCodeRow>>;
    /// Records the authorization code (its digest) the grant was minted from.
    fn set_mcp_grant_code(&self, grant_id: &str, code_digest: &str) -> StoreResult<()>;
    /// The stored grant minted from the authorization code.
    fn mcp_grant_of_code(&self, code_digest: &str) -> StoreResult<Option<String>>;
    /// The user's grants, newest first.
    fn mcp_grants_of(&self, user_id: i64) -> StoreResult<Vec<McpGrantRow>>;
    /// Deletes codes older than `code_ttl`, expired access tokens, expired unconsumed refresh
    /// tokens, and grants expired or revoked (with their tokens). A consumed refresh token is
    /// kept until its grant ends, so a replay within the grant's life still revokes it.
    fn purge_mcp(&self, now: i64, code_ttl: i64) -> StoreResult<()>;

    // import
    fn import_state(&self, owner: &str) -> StoreResult<ImportState>;
    fn insert_imported_agent(&self, a: &ImportedAgent) -> StoreResult<()>;

    // diagnostics
    /// "ok" when the store is consistent, else the backend's finding.
    fn integrity_check(&self) -> StoreResult<String>;
    fn count_bound_agents(&self) -> StoreResult<i64>;
    /// The owner's unbound agents with pending notifications as (canonical name, count), by name.
    fn unbound_waiting(&self, owner_id: i64) -> StoreResult<Vec<(String, i64)>>;
    /// Notifications in `statuses` whose recipient agent belongs to the owner.
    fn count_notifications(&self, owner_id: i64, statuses: &[&str]) -> StoreResult<i64>;
}

/// The migration preview's evidence (DESIGN-v2.md §9), one row per relating message. A message is
/// imported when the board created no notification for it and it is dated before a notified
/// message committed earlier: the importer creates none and writes kond's dates, while traffic
/// sent here is dated at its commit.
/// Both dialects: SQLite binds `$1`, `$2` by position.
pub(crate) const HOST_EVIDENCE: &str = "WITH notified AS (SELECT DISTINCT message_id FROM notifications),
    dated AS (
        SELECT m.message_id, m.created_at, n.message_id IS NOT NULL AS native,
               MAX(CASE WHEN n.message_id IS NOT NULL THEN m.created_at END)
                   OVER (ORDER BY m.commit_seq ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS prior
        FROM messages m LEFT JOIN notified n ON n.message_id = m.message_id),
    mine AS (SELECT agent_id, owner_id FROM agents WHERE owner_id = $1 AND host_id = $2 AND address_kind IS NOT NULL),
    ev AS (
        SELECT r.agent_id, 'dm' AS via, ou.name || '/' || o.name_lower AS partner, m.message_id, m.commit_seq
        FROM mine r
        JOIN messages m ON m.channel_id IS NULL AND (m.sender_agent_id = r.agent_id OR m.recipient_agent_id = r.agent_id)
        JOIN agents o ON o.agent_id = CASE WHEN m.sender_agent_id = r.agent_id THEN m.recipient_agent_id
                                           ELSE m.sender_agent_id END
        JOIN users ou ON ou.user_id = o.owner_id
        WHERE o.owner_id <> r.owner_id
        UNION ALL
        SELECT r.agent_id, 'channel', '#' || c.name_lower, m.message_id, m.commit_seq
        FROM mine r
        JOIN messages m ON m.sender_agent_id = r.agent_id AND m.channel_id IS NOT NULL
        JOIN channels c ON c.channel_id = m.channel_id
        WHERE EXISTS (SELECT 1 FROM memberships x JOIN agents xa ON xa.agent_id = x.agent_id
                      WHERE x.channel_id = m.channel_id AND xa.owner_id <> r.owner_id)
           OR EXISTS (SELECT 1 FROM messages p JOIN agents pa ON pa.agent_id = p.sender_agent_id
                      WHERE p.channel_id = m.channel_id AND pa.owner_id <> r.owner_id))
    SELECT ev.agent_id, ev.via, ev.partner, d.created_at,
           CASE WHEN NOT d.native AND d.prior IS NOT NULL AND d.created_at < d.prior THEN 'imported' ELSE 'later' END
    FROM ev JOIN dated d ON d.message_id = ev.message_id
    ORDER BY ev.agent_id, ev.commit_seq";

// --- events -------------------------------------------------------------------

/// What a committed write tells the servers, on every replica.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wake {
    /// Pending work for recipients bound on this host.
    Host(String),
    /// Anything may have changed (e.g. events were missed while the Postgres
    /// listener reconnected).
    All,
    /// This bridge instance was fenced by a newer one: close its connection.
    Fenced(String),
    /// A key of this host was revoked or its user disabled: close the host's connection.
    Revoked(String),
    /// The board changed in ways the web UI shows ([`topics`] bits); carries no content.
    Board(u8),
}

/// What a [`Wake::Board`] says changed.
pub mod topics {
    /// Messages, read positions, reactions, memberships.
    pub const MESSAGES: u8 = 1;
    /// Notifications and attempts.
    pub const DELIVERY: u8 = 2;
    /// Bindings, pins, profiles, bridges, endpoints.
    pub const FLEET: u8 = 4;
    /// Agent machine records.
    pub const MACHINE: u8 = 8;
    pub const ALL: u8 = MESSAGES | DELIVERY | FLEET | MACHINE;
}

/// Raised after a write transaction commits that made a notification pending
/// (new, retried or abandoned), rebound an agent onto a host, or fenced a
/// bridge instance. SQLite raises it in-process; Postgres sends NOTIFY in the
/// transaction and every replica's listener raises it on receipt, so a bridge
/// connected to any replica hears it. Pollers still poll on a fallback
/// interval: a wake is a hint, not a queue.
pub struct PendingSignal {
    tx: broadcast::Sender<Wake>,
    generation: Mutex<u64>,
    changed: Condvar,
}

impl Default for PendingSignal {
    fn default() -> PendingSignal {
        PendingSignal {
            tx: broadcast::channel(256).0,
            generation: Mutex::new(0),
            changed: Condvar::new(),
        }
    }
}

impl PendingSignal {
    pub fn raise(&self, wake: Wake) {
        let pending = !matches!(wake, Wake::Fenced(_) | Wake::Revoked(_) | Wake::Board(_));
        let _ = self.tx.send(wake);
        if pending {
            *self.generation.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            self.changed.notify_all();
        }
    }

    pub fn subscribe(&self) -> PendingWatch {
        PendingWatch {
            rx: self.tx.subscribe(),
        }
    }

    /// Every event, fences included (the server's connection registry).
    pub fn events(&self) -> broadcast::Receiver<Wake> {
        self.tx.subscribe()
    }

    /// Blocks until any pending-work wake or `fallback` elapses; true when
    /// woken. For blocking-thread pollers (the local daemon's bridge loop).
    pub fn wait_blocking(&self, fallback: Duration) -> bool {
        let deadline = Instant::now() + fallback;
        let mut generation = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        let start = *generation;
        while *generation == start {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            generation = self
                .changed
                .wait_timeout(generation, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

/// One poller's subscription to [`PendingSignal`].
pub struct PendingWatch {
    rx: broadcast::Receiver<Wake>,
}

impl PendingWatch {
    /// Returns true when work for `host` may be pending, false after
    /// `fallback` without a matching wake.
    pub async fn wait(&mut self, host: &str, fallback: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + fallback;
        loop {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Err(_) => return false,
                Ok(Ok(Wake::Host(h))) if h != host => continue,
                Ok(Ok(Wake::Fenced(_) | Wake::Revoked(_) | Wake::Board(_))) => continue,
                Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => return true,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    tokio::time::sleep_until(deadline).await;
                    return false;
                }
            }
        }
    }
}

/// What to announce after a commit, collected while the transaction runs.
#[derive(Default)]
pub(crate) struct Wakes {
    /// Notifications made pending; their recipients' hosts are looked up at commit.
    pub notifications: BTreeSet<String>,
    /// Hosts an agent was bound onto (its pending notifications became claimable there).
    pub hosts: BTreeSet<String>,
    /// Bridge instances fenced by this transaction.
    pub fenced: BTreeSet<String>,
    /// Hosts whose keys this transaction revoked (or whose user it disabled).
    pub revoked: BTreeSet<String>,
    /// Board changes announced to the browsers ([`topics`] bits).
    pub board: u8,
}

impl Wakes {
    pub fn is_empty(&self) -> bool {
        self.notifications.is_empty()
            && self.hosts.is_empty()
            && self.fenced.is_empty()
            && self.revoked.is_empty()
            && self.board == 0
    }
}
