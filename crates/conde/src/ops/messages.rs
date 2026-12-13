//! Messages: send (with notification intents), inbox, read, reactions,
//! search, receipts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use super::agents::{self, Agent};
use super::channels::{self, Channel};
use super::web;
use crate::address::{Kind, normalize_channel};
use crate::dispatch::{
    Ctx, OpResult, bad_request, forbidden, not_found, one_line, opt_i64, opt_str, str_param,
    too_large,
};
use crate::protocol::{MAX_ATTACHMENT, MAX_MESSAGE_ATTACHMENTS, MAX_TEXT, PAGE, SEARCH_SCAN};
use crate::store::{EndpointRow, NewMessage, NewNotification, SearchScope, Tx, topics};
use crate::util::{After, is_ulid, iso_from_ms, ms_from_iso, new_ulid, parse_after};

static MENTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"@([A-Za-z0-9_](?:[A-Za-z0-9_./\-]*[A-Za-z0-9_])?)").expect("mention regex")
});

/// Lowercased `@name` / `@owner/name` tokens in a body.
pub fn mentions_in(text: &str) -> BTreeSet<String> {
    MENTION
        .captures_iter(text)
        .map(|c| c[1].to_lowercase())
        .collect()
}

pub enum Target<'a> {
    Agent(&'a Agent),
    Channel(&'a Channel),
}

pub struct NewAttachment {
    pub filename: String,
    pub bytes: Vec<u8>,
}

/// A committed message: its id, its seq, and the @mentions not delivered (a human mentioned in
/// a channel on a shared board), each as `not delivered: @x is a human`.
pub struct Inserted {
    pub id: String,
    pub seq: i64,
    pub not_delivered: Vec<String>,
}

/// Commit a message plus its attachments and notification intents.
/// DMs and @mentions push; a plain channel post pushes the members whose notify setting is
/// `all` and only badges the others; a human's channel post pushes to every member; a mention
/// wins over a post; the sender is never notified. On a shared board a human gets a
/// notification only of a page (`page`: `blocked` or `done`), so no mention, `@everybody`,
/// post or later path reaches one.
pub fn insert_message(
    ctx: &Ctx,
    sender: &Agent,
    target: Target,
    text: &str,
    reply_to: Option<&str>,
    attachments: Vec<NewAttachment>,
    page: Option<&str>,
) -> OpResult<Inserted> {
    let id = new_ulid();
    let (recipient, channel) = match target {
        Target::Agent(a) => (Some(a.id.as_str()), None),
        Target::Channel(c) => (None, Some(c.id.as_str())),
    };
    let created_at = ctx.now_iso();
    let seq = ctx.db.insert_message(&NewMessage {
        id: &id,
        sender_id: &sender.id,
        recipient_id: recipient,
        channel_id: channel,
        text,
        reply_to,
        created_at: &created_at,
    })?;
    if let Some(kind) = page {
        ctx.db.set_message_page(&id, kind)?;
    }
    for a in attachments {
        ctx.db
            .insert_attachment(&new_ulid(), &id, &a.filename, &a.bytes)?;
    }
    let mut push: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut not_delivered = Vec::new();
    match target {
        Target::Agent(r) => {
            push.insert(r.id.clone(), "dm");
        }
        Target::Channel(c) => {
            let members = channels::member_ids(ctx.db, &c.id)?;
            if sender.is_human() {
                push.extend(members.iter().map(|m| (m.clone(), "post")));
            } else {
                let all = ctx.db.channel_notify_all_ids(&c.id)?;
                push.extend(all.into_iter().map(|m| (m, "post")));
            }
            for m in mentions_in(text) {
                if m == "everybody" {
                    push.extend(members.iter().map(|m| (m.clone(), "mention")));
                } else if let Some(agent) = mentioned_agent(ctx, sender, &m)? {
                    if ctx.board.is_some() && agent.is_human() {
                        not_delivered.push(format!("not delivered: @{m} is a human"));
                        continue;
                    }
                    push.insert(agent.id, "mention");
                }
            }
        }
    }
    push.remove(&sender.id);
    for (rcpt, kind) in push {
        let Some(agent) = agents::by_id(ctx.db, &rcpt)? else {
            continue;
        };
        if ctx.board.is_some() && agent.is_human() && page.is_none() {
            continue;
        }
        ctx.db.insert_notification(&NewNotification {
            id: &format!("{id}.{rcpt}"),
            message_id: &id,
            recipient_id: &rcpt,
            kind,
            binding_version: agent.binding_version,
            next_attempt_at: ctx.now_ms,
        })?;
    }
    Ok(Inserted {
        id,
        seq,
        not_delivered,
    })
}

/// A mention resolves in the sender's namespace unless qualified; only
/// registered names count.
fn mentioned_agent(ctx: &Ctx, sender: &Agent, token: &str) -> OpResult<Option<Agent>> {
    let qualified = if token.contains('/') {
        token.to_string()
    } else {
        format!("{}/{token}", sender.owner)
    };
    Ok(agents::find(ctx, &qualified)
        .unwrap_or(None)
        .filter(|a| a.address.is_some()))
}

// --- message rows -----------------------------------------------------------

pub use crate::store::Message as MsgRow;

pub fn msg_by_id(db: &dyn Tx, id: &str) -> OpResult<Option<MsgRow>> {
    Ok(db.message_by_id(id)?)
}

/// DM parties and channel members see a message; nobody else does.
fn visible(db: &dyn Tx, me: &Agent, m: &MsgRow) -> OpResult<bool> {
    Ok(match &m.channel_id {
        Some(c) => channels::read_seq(db, c, &me.id)?.is_some(),
        None => m.sender_id == me.id || m.recipient_id.as_deref() == Some(me.id.as_str()),
    })
}

/// A message by id, or not_found when it does not exist for `me`.
fn visible_msg(ctx: &Ctx, me: &Agent, id: &str) -> OpResult<MsgRow> {
    let missing = || not_found(format!("no message '{id}' visible to you"));
    if !is_ulid(id) {
        return Err(missing());
    }
    let m = msg_by_id(ctx.db, id)?.ok_or_else(missing)?;
    if !visible(ctx.db, me, &m)? {
        return Err(missing());
    }
    Ok(m)
}

pub(crate) fn view(db: &dyn Tx, m: &MsgRow) -> OpResult<Value> {
    let attachments: Vec<Value> = db
        .attachment_list(&m.id)?
        .into_iter()
        .map(|a| json!({"attachment_id": a.id, "filename": a.filename, "size": a.size}))
        .collect();
    let mut reactions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (emoji, who) in db.reactions(&m.id)? {
        reactions.entry(emoji).or_default().push(who);
    }
    let reactions: Vec<Value> = reactions
        .into_iter()
        .map(|(emoji, by)| json!({"emoji": emoji, "by": by}))
        .collect();
    Ok(json!({
        "message_id": m.id, "seq": m.seq, "place": m.place(), "from": m.sender, "to": m.to(),
        "date": m.created_at, "reply_to": m.reply_to, "text": m.text,
        "attachments": attachments, "reactions": reactions,
    }))
}

// --- ops ----------------------------------------------------------------------

pub fn send(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    let me = ctx.me()?;
    let text = str_param(body, "text")?;
    if text.len() > MAX_TEXT {
        return Err(too_large(format!(
            "text is {} bytes; the limit is {MAX_TEXT}",
            text.len()
        )));
    }
    let reply_to = opt_str(body, "reply_to")?;
    if let Some(r) = reply_to {
        visible_msg(ctx, &me, r)?;
    }
    let attachments = decode_attachments(body)?;
    let to = body
        .get("to")
        .ok_or_else(|| bad_request("missing field 'to'"))?;
    let (inserted, to_name) = if let Some(name) = to.get("agent").and_then(Value::as_str) {
        // A local board queues for a name that is not registered now; a shared board addresses
        // published names only.
        let rcpt = match ctx.board {
            Some(_) => agents::lookup_bound(ctx, name)?,
            None => agents::find(ctx, name)?
                .ok_or_else(|| not_found(format!("no agent registered as '{name}'")))?,
        };
        let probe_reply = super::machines::is_probe_reply(ctx, &me, reply_to)?;
        // the startup probe comes from the owner's human row, so its answer goes there
        let to_own_human = probe_reply && rcpt.owner_id == me.owner_id;
        if ctx.board.is_some() && rcpt.is_human() && !to_own_human {
            return Err(forbidden(if rcpt.owner_id == me.owner_id {
                "use `conde page` to reach your human".to_string()
            } else {
                format!(
                    "humans are reached through their own agents; message one of `{}`'s agents instead",
                    rcpt.owner
                )
            }));
        }
        let to = rcpt.canonical();
        let inserted = insert_message(
            ctx,
            &me,
            Target::Agent(&rcpt),
            text,
            reply_to,
            attachments,
            None,
        )?;
        if probe_reply {
            super::machines::mark_ready(ctx, me.owner_id)?;
        }
        (inserted, to)
    } else if let Some(raw) = to.get("channel").and_then(Value::as_str) {
        let channel = channels::member_channel(ctx, &me, raw)?;
        let to = format!("#{}", channel.name);
        (
            insert_message(
                ctx,
                &me,
                Target::Channel(&channel),
                text,
                reply_to,
                attachments,
                None,
            )?,
            to,
        )
    } else {
        return Err(bad_request(
            "'to' must be {\"agent\": name} or {\"channel\": \"#name\"}",
        ));
    };
    let mut out = json!({"message_id": inserted.id, "seq": inserted.seq, "to": to_name});
    if !inserted.not_delivered.is_empty() {
        out["not_delivered"] = json!(inserted.not_delivered);
    }
    Ok(out)
}

fn decode_attachments(body: &Value) -> OpResult<Vec<NewAttachment>> {
    let Some(list) = body.get("attachments").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let list = list
        .as_array()
        .ok_or_else(|| bad_request("'attachments' must be a list"))?;
    let mut out: Vec<NewAttachment> = Vec::new();
    let mut total = 0usize;
    for item in list {
        let name = str_param(item, "filename")?;
        let base = name.rsplit('/').next().unwrap_or_default().trim();
        if base.is_empty() || base == "." || base == ".." || base.len() > 255 {
            return Err(bad_request(format!("bad attachment filename '{name}'")));
        }
        one_line(base, "attachment filename")?;
        let bytes = B64
            .decode(str_param(item, "data")?)
            .map_err(|e| bad_request(format!("attachment '{base}': bad base64: {e}")))?;
        if bytes.len() > MAX_ATTACHMENT {
            return Err(too_large(format!(
                "attachment '{base}' is {} bytes; the limit is {MAX_ATTACHMENT}",
                bytes.len()
            )));
        }
        total += bytes.len();
        if total > MAX_MESSAGE_ATTACHMENTS {
            return Err(too_large(format!(
                "attachments exceed {MAX_MESSAGE_ATTACHMENTS} bytes per message"
            )));
        }
        let mut filename = base.to_string();
        let mut n = 1;
        while out.iter().any(|a| a.filename == filename) {
            n += 1;
            filename = match base.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() => format!("{stem}-{n}.{ext}"),
                _ => format!("{base}-{n}"),
            };
        }
        out.push(NewAttachment { filename, bytes });
    }
    Ok(out)
}

/// Unread DMs plus unread channel posts by others, oldest first, paged.
pub fn inbox(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    let me = ctx.me()?;
    let after = opt_i64(body, "after")?.unwrap_or(0);
    let rows = ctx.db.inbox(&me.id, after, PAGE as i64 + 1)?;
    let (items, next) = page(rows);
    let items: Vec<Value> = items
        .iter()
        .map(|m| {
            json!({"kind": m.place(), "message_id": m.id, "seq": m.seq, "from": m.sender,
                        "date": m.created_at, "preview": m.preview()})
        })
        .collect();
    Ok(json!({"items": items, "next_cursor": next}))
}

fn page(mut rows: Vec<MsgRow>) -> (Vec<MsgRow>, Option<i64>) {
    if rows.len() > PAGE {
        rows.truncate(PAGE);
        let next = rows.last().map(|m| m.seq);
        (rows, next)
    } else {
        (rows, None)
    }
}

/// Marks `rows` read for `me`, and settles `me`'s notifications of them as read while still
/// open: a hold or an acceptance that landed before the read is not left standing (counted as
/// held, reopened on a reconnect) for a message already read. A DM settles by itself; a channel
/// cursor reads everything up to it, so each channel moves once to its page maximum and every
/// open notification below the resulting cursor settles in one update.
fn mark_read(ctx: &Ctx, me: &Agent, rows: &[MsgRow]) -> OpResult<()> {
    let mut settled = false;
    let mut cursors: Vec<(&str, i64)> = Vec::new();
    for m in rows {
        match &m.channel_id {
            Some(c) => match cursors.iter_mut().find(|(id, _)| id == c) {
                Some((_, seq)) => *seq = (*seq).max(m.seq),
                None => cursors.push((c, m.seq)),
            },
            None if m.recipient_id.as_deref() == Some(me.id.as_str()) => {
                ctx.db.mark_dm_read(&m.id, &me.id, &ctx.now_iso())?;
                settled |= ctx.db.settle_read(&m.id, &me.id)?;
            }
            None => {}
        }
    }
    for (c, seq) in cursors {
        channels::advance_cursor(ctx.db, c, &me.id, seq)?;
        let cursor = channels::read_seq(ctx.db, c, &me.id)?.unwrap_or(seq);
        settled |= ctx.db.settle_read_in_channel(c, &me.id, cursor)? > 0;
    }
    if settled {
        ctx.db.announce(topics::DELIVERY);
    }
    Ok(())
}

/// Return and mark read: one message by id, one channel's unread, or all.
pub fn read(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    let me = ctx.me()?;
    let rows = if let Some(id) = opt_str(body, "id")? {
        vec![visible_msg(ctx, &me, id)?]
    } else if let Some(raw) = opt_str(body, "channel")? {
        let channel = channels::member_channel(ctx, &me, raw)?;
        ctx.db
            .unread_in_channel(&channel.id, &me.id, PAGE as i64 + 1)?
    } else {
        ctx.db.unread_all(&me.id, PAGE as i64 + 1)?
    };
    let (rows, next) = page(rows);
    mark_read(ctx, &me, &rows)?;
    let messages = rows
        .iter()
        .map(|m| view(ctx.db, m))
        .collect::<OpResult<Vec<_>>>()?;
    Ok(json!({"messages": messages, "more": next.is_some()}))
}

pub fn get(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    let me = ctx.me()?;
    let m = visible_msg(ctx, &me, str_param(body, "id")?)?;
    Ok(json!({"message": view(ctx.db, &m)?}))
}

pub fn attachment_get(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    let me = ctx.me()?;
    let id = str_param(body, "attachment_id")?;
    let missing = || not_found(format!("no attachment '{id}' visible to you"));
    let att = ctx.db.attachment(id)?.ok_or_else(missing)?;
    let (message_id, filename, bytes) = (att.message_id, att.filename, att.bytes);
    visible_msg(ctx, &me, &message_id).map_err(|_| missing())?;
    Ok(
        json!({"attachment_id": id, "message_id": message_id, "filename": filename,
              "size": bytes.len(), "data": B64.encode(&bytes)}),
    )
}

/// Set (not toggle) one reaction; reactions never notify.
pub fn reaction_set(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    let me = ctx.me()?;
    let m = visible_msg(ctx, &me, str_param(body, "message_id")?)?;
    let emoji = str_param(body, "emoji")?.trim();
    if emoji.is_empty() || emoji.chars().count() > 16 {
        return Err(bad_request("emoji must be 1-16 characters"));
    }
    one_line(emoji, "emoji")?;
    let present = body
        .get("present")
        .and_then(Value::as_bool)
        .ok_or_else(|| bad_request("missing boolean field 'present'"))?;
    ctx.db.set_reaction(&m.id, &me.id, emoji, present)?;
    Ok(json!({"message_id": m.id, "emoji": emoji, "present": present, "place": m.place()}))
}

/// Messages a search reads per store round trip.
pub(crate) const SEARCH_BATCH: i64 = 500;

/// Case-insensitive regex over what the caller can see (joined channels and
/// own DMs), optionally narrowed to one channel or DM partner.
pub fn search(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    let me = ctx.me()?;
    search_in(ctx, body, |after, scope, from_day| {
        Ok(ctx
            .db
            .search_scan(&me.id, after, scope, from_day, SEARCH_BATCH)?)
    })
}

/// The search loop over `scan` (a batch of what the caller may see after a cursor, in scope,
/// dated on or after a day when given).
pub(crate) fn search_in(
    ctx: &Ctx,
    body: &Value,
    scan: impl Fn(i64, SearchScope, Option<&str>) -> OpResult<Vec<MsgRow>>,
) -> OpResult<Value> {
    let pattern = str_param(body, "pattern")?;
    let rx = RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
        .map_err(|e| bad_request(format!("bad pattern: {e}")))?;
    let After {
        cursor: after,
        time: since,
    } = match body.get("after") {
        Some(Value::String(s)) => parse_after(s).map_err(bad_request)?,
        _ => After::cursor(opt_i64(body, "after")?.unwrap_or(0)),
    };
    let (channel, partner);
    let scope = match opt_str(body, "target")? {
        None => SearchScope::All,
        Some(t) if t.starts_with('#') => {
            channel = normalize_channel(t)
                .ok_or_else(|| bad_request(format!("invalid channel '{t}'")))?;
            SearchScope::Channel(&channel)
        }
        Some(t) => {
            partner = agents::find(ctx, t)?
                .ok_or_else(|| not_found(format!("no agent named '{t}'")))?
                .id;
            SearchScope::Partner(&partner)
        }
    };
    let mut hits = Vec::new();
    let mut next = None;
    let mut cursor = after;
    // A time search reads only messages dated from the day before the cutoff's UTC date (which
    // covers any offset a stored date carries), from where they begin: older history, even copied
    // in after newer messages, is neither read nor counted against the scan budget. The
    // per-message filter below stays exact.
    let from_day = since.map(|t| iso_from_ms(t - 86_400_000)[..10].to_string());
    if let Some(day) = &from_day {
        match ctx.db.first_seq_from_day(day)? {
            Some(first) => cursor = cursor.max(first - 1),
            None => return Ok(json!({"hits": [], "next_cursor": null})),
        }
    }
    let (mut scanned, mut partial) = (0i64, false);
    'scan: loop {
        let batch = scan(cursor, scope, from_day.as_deref())?;
        for m in &batch {
            cursor = m.seq;
            scanned += 1;
            // a message whose date does not parse is not known to be later
            if since.is_some_and(|t| ms_from_iso(&m.created_at).is_none_or(|c| c <= t)) {
                continue;
            }
            let Some(line) = m.text.lines().find(|l| rx.is_match(l)) else {
                continue;
            };
            if hits.len() == PAGE {
                // a time search continues with its cutoff: `<seq>@<time>`
                next = hits
                    .last()
                    .and_then(|h: &Value| h["seq"].as_i64())
                    .map(|seq| {
                        After {
                            cursor: seq,
                            time: since,
                        }
                        .wire()
                    });
                break 'scan;
            }
            hits.push(
                json!({"place": m.place(), "message_id": m.id, "seq": m.seq, "from": m.sender,
                             "date": m.created_at, "line": line.trim()}),
            );
        }
        if (batch.len() as i64) < SEARCH_BATCH {
            break;
        }
        // The scan budget: answer with what was found and continue from here on the next call.
        if scanned >= SEARCH_SCAN {
            next = Some(
                After {
                    cursor,
                    time: since,
                }
                .wire(),
            );
            partial = true;
            break;
        }
    }
    let mut out = json!({"hits": hits, "next_cursor": next});
    if partial {
        out["partial"] = json!(true);
        out["scanned"] = json!(scanned);
    }
    Ok(out)
}

/// The caller's sent messages with read state (DM: read time; channel: how
/// many other members have read past it).
pub fn receipts(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    let me = ctx.me()?;
    let after = opt_i64(body, "after")?.unwrap_or(0);
    let rows = ctx.db.sent_by(&me.id, after, PAGE as i64 + 1)?;
    let (rows, next) = page(rows);
    let mut out = Vec::with_capacity(rows.len());
    for m in &rows {
        let (status, delivery) = receipt(ctx, m)?;
        let mut row = json!({"message_id": m.id, "seq": m.seq, "to": m.to(), "status": status, "delivery": delivery});
        if m.page.is_some() {
            row["slack"] = json!(slack_state(ctx, m)?);
        }
        out.push(row);
    }
    Ok(json!({"receipts": out, "next_cursor": next}))
}

/// What the board's Slack send of a page did: `pending`, `sent` (Slack accepted it),
/// `failed (<Slack's error>)`, or
/// `not sent (<why>)`. Slack attempts are hidden from every other receipt; a page shows them,
/// because its sender must know whether the human was reached.
fn slack_state(ctx: &Ctx, m: &MsgRow) -> OpResult<String> {
    let old =
        ms_from_iso(&m.created_at).is_some_and(|at| ctx.now_ms - at > crate::slack::MAX_AGE_MS);
    Ok(match ctx.db.slack_attempt(&m.id)? {
        Some((status, _)) if status == "delivered" => "sent".to_string(),
        Some((status, reason)) if status == "refused" => {
            format!("failed ({})", reason.unwrap_or_default())
        }
        // only a read drops a send; nothing marks a web-bound human's DM read today
        Some((status, _)) if status == "dropped" => "not sent (read before the post)".to_string(),
        _ if old => "not sent (unread past the hour a page is sent in)".to_string(),
        _ => "pending".to_string(),
    })
}

/// A message's read state (DM: read time; channel: how many members other than the sender
/// have read past it) and, for a DM, its push state.
fn receipt(ctx: &Ctx, m: &MsgRow) -> OpResult<(String, Option<String>)> {
    Ok(match (&m.channel_id, &m.recipient_id) {
        (Some(c), _) => {
            let (read, total) = ctx.db.channel_read_count(c, &m.sender_id, m.seq)?;
            (format!("read by {read}/{total}"), None)
        }
        (None, Some(r)) => {
            let read = ctx.db.dm_read_at(&m.id, r)?;
            (
                read.map_or_else(|| "unread".to_string(), |at| format!("read {at}")),
                dm_delivery(ctx, &m.id, r)?,
            )
        }
        (None, None) => (String::new(), None),
    })
}

/// `message.feed {after?, last?, agent?, channel?}` for `conde watch`: messages after the seq
/// cursor `after`, oldest first, a page at most, with each one's first line and receipt; without
/// `after`, the newest `last` (default a page). What the caller can search (own DMs, joined
/// channels); a human on the local board sees every message, all of this host's agents.
/// `agent` keeps what that agent sent or received, `channel` one channel. `cursor` is where the
/// next call continues; when nothing was committed after `after`, the answer is an empty page
/// read from the end of the primary key alone.
pub fn feed(ctx: &Ctx, body: &Value) -> OpResult<Value> {
    // A human on a shared board reads as the owner: what their agents can read (the owner view
    // rule), with or without a published name of their own.
    if ctx.board.is_some() && ctx.actor_address()?.kind == Kind::Human {
        let (rows, cursor) = owner_feed(ctx, body)?;
        return feed_page(ctx, &rows, cursor);
    }
    let me = ctx.me()?;
    let viewer = (ctx.board.is_some() || !me.is_human()).then_some(me.id.as_str());
    let agent = match opt_str(body, "agent")? {
        Some(name) => Some(
            agents::find(ctx, name)?
                .ok_or_else(|| not_found(format!("no agent named '{name}'")))?
                .id,
        ),
        None => None,
    };
    let channel = match opt_str(body, "channel")? {
        Some(raw) => Some(
            normalize_channel(raw)
                .ok_or_else(|| bad_request(format!("invalid channel '{raw}'")))?,
        ),
        None => None,
    };
    let (agent, channel) = (agent.as_deref(), channel.as_deref());
    let top = ctx.db.last_seq()?;
    let (rows, cursor) = match opt_i64(body, "after")? {
        Some(after) if after >= top => (Vec::new(), after),
        Some(after) => {
            let mut rows =
                ctx.db
                    .feed_scan(viewer, after, top, agent, channel, false, PAGE as i64 + 1)?;
            if rows.len() > PAGE {
                rows.truncate(PAGE);
                let last = rows[PAGE - 1].seq;
                (rows, last)
            } else {
                (rows, top)
            }
        }
        None => {
            let last = opt_i64(body, "last")?
                .unwrap_or(PAGE as i64)
                .clamp(0, PAGE as i64);
            let mut rows = ctx
                .db
                .feed_scan(viewer, 0, top, agent, channel, true, last)?;
            rows.reverse();
            (rows, top)
        }
    };
    feed_page(ctx, &rows, cursor)
}

/// [`feed`] for a human on a shared board: the owner's index ranges (`owner.feed`'s), `agent`
/// one of the owner's agents, `channel` one an own agent is in. After `after`, the oldest page
/// above it, read oldest first (one page per call however far behind the cursor is).
fn owner_feed(ctx: &Ctx, body: &Value) -> OpResult<(Vec<MsgRow>, i64)> {
    let agent = match opt_str(body, "agent")? {
        Some(_) => Some(web::own_agent(ctx, body)?),
        None => None,
    };
    let (ranges, _, _) = web::owner_ranges(ctx, agent.as_ref(), None, opt_str(body, "channel")?)?;
    let (owner, top) = (ctx.p.user_id, ctx.db.last_seq()?);
    match opt_i64(body, "after")? {
        Some(after) if after >= top => Ok((Vec::new(), after)),
        Some(after) => {
            let mut rows =
                ctx.db
                    .owner_feed(owner, &ranges, after, top + 1, PAGE as i64 + 1, true)?;
            if rows.len() > PAGE {
                rows.truncate(PAGE);
                let last = rows[PAGE - 1].seq;
                Ok((rows, last))
            } else {
                Ok((rows, top))
            }
        }
        None => {
            let last = opt_i64(body, "last")?
                .unwrap_or(PAGE as i64)
                .clamp(0, PAGE as i64);
            let mut rows = ctx.db.owner_feed(owner, &ranges, 0, top + 1, last, false)?;
            rows.reverse();
            Ok((rows, top))
        }
    }
}

/// The answer of [`feed`]: each row's first line and receipt, and where the next call continues.
fn feed_page(ctx: &Ctx, rows: &[MsgRow], cursor: i64) -> OpResult<Value> {
    let mut out = Vec::with_capacity(rows.len());
    for m in rows {
        let (status, delivery) = receipt(ctx, m)?;
        let line = m
            .text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        out.push(json!({"message_id": m.id, "seq": m.seq, "date": m.created_at, "from": m.sender, "to": m.to(),
                        "line": line, "status": status, "delivery": delivery}));
    }
    Ok(json!({"messages": out, "cursor": cursor}))
}

/// The push state of a DM to its recipient: the notification's status, with
/// the last attempt's outcome while a retry is pending.
fn dm_delivery(ctx: &Ctx, message_id: &str, recipient: &str) -> OpResult<Option<String>> {
    let row = ctx.db.dm_delivery(message_id, recipient)?;
    if row.as_ref().is_some_and(|d| d.status == "pending") && offline(ctx, recipient)? {
        return Ok(Some("waiting (recipient offline)".to_string()));
    }
    Ok(row.map(|d| match (d.status.as_str(), d.last_attempt) {
        ("pending", Some(last)) => match d.reason {
            Some(why) => format!("retrying after {last} ({why})"),
            None => format!("retrying after {last}"),
        },
        ("dispatching", _) => "sending".to_string(),
        _ => d.status.clone(),
    }))
}

/// Whether the recipient is a Claude session, an Antigravity conversation or a mailbox that is
/// not a live endpoint: no attempt is made until it is back.
fn offline(ctx: &Ctx, recipient: &str) -> OpResult<bool> {
    let address = agents::by_id(ctx.db, recipient)?.and_then(|a| a.address);
    let Some(a) =
        address.filter(|a| matches!(a.kind, Kind::Claude | Kind::Antigravity | Kind::Mailbox))
    else {
        return Ok(false);
    };
    let live =
        |e: EndpointRow| e.host == a.host && e.kind == a.kind.as_str() && e.target == a.target;
    Ok(!ctx.db.endpoint_rows()?.into_iter().any(live))
}

pub fn forbid_non_member(raw: &str) -> crate::dispatch::OpError {
    forbidden(format!("not a member of '{raw}' (conde join '{raw}')"))
}
