//! The daemon's own ops (DESIGN-v2.md §5, §9): publication, the board list, forgetting an
//! alias, and the one-time migration. Each remote mutation is written as a `board_ops` row
//! before its first call and resumed with the same key after a crash or a lost answer.

use std::sync::Arc;

use serde_json::{Value, json};

use super::board::{self, BoardConn, OpOutcome, Status};
use super::{Core, Refusal};
use crate::address::{Address, Kind, normalize_name};
use crate::boards;
use crate::protocol::v2::{
    LOCAL_BOARD, Manifest, ManifestRow, MigrateBody, PublishBody, Published, PublishedKind,
    RenameBody, UnpublishBody, op,
};
use crate::protocol::{ErrorCode, Request};
use crate::store::Tx;
use crate::store::local::{
    BoardOp, BoardOpKind, BoardOpState, LocalTx, Publication, PublicationState,
};
use crate::util::{iso_from_ms, new_ulid, now_ms};

fn refuse(code: ErrorCode, message: impl Into<String>) -> Refusal {
    (code, message.into())
}

fn internal(e: anyhow::Error) -> Refusal {
    (ErrorCode::Internal, format!("{e:#}"))
}

/// The board a daemon op names: its body's `board`, else `--board`.
fn board_of(core: &Core, req: &Request) -> Result<Arc<BoardConn>, Refusal> {
    let alias = req
        .board
        .as_deref()
        .or(req.body.get("board").and_then(Value::as_str))
        .ok_or_else(|| {
            refuse(
                ErrorCode::BadRequest,
                "name the shared board: --board <alias>",
            )
        })?;
    if alias == LOCAL_BOARD {
        return Err(refuse(
            ErrorCode::BadRequest,
            "the local board needs no publication; name a shared board",
        ));
    }
    core.board(alias).ok_or_else(|| {
        refuse(
            ErrorCode::NotFound,
            crate::surface::unknown_board(alias, &core.enrolled()),
        )
    })
}

/// Forgetting a board is the human's.
fn require_human(core: &Core, req: &Request, what: &str) -> Result<(), Refusal> {
    let human = req
        .actor
        .as_deref()
        .and_then(|a| Address::parse_v1(a, &core.principal.host).ok())
        .is_some_and(|a| a.kind == Kind::Human);
    if human {
        Ok(())
    } else {
        Err(refuse(
            ErrorCode::Forbidden,
            format!("{what} is set by your human"),
        ))
    }
}

/// Who ran a host operation, for the audit line: the caller's address as the socket gave it.
fn caller(core: &Core, req: &Request) -> String {
    match req.actor.as_deref() {
        Some(raw) => Address::parse_v1(raw, &core.principal.host)
            .map(|a| a.to_string())
            .unwrap_or_else(|_| raw.to_string()),
        None => "an unidentified caller".to_string(),
    }
}

fn usable(conn: &BoardConn) -> Result<(), Refusal> {
    match conn.status() {
        Status::Running => Ok(()),
        Status::NotMigrated => Err(refuse(
            ErrorCode::Conflict,
            format!("{}: not migrated (run conde setup)", conn.alias),
        )),
        Status::Stopped(why) | Status::Broken(why) => Err(refuse(
            ErrorCode::Conflict,
            format!("{}: {why}", conn.alias),
        )),
        Status::Moved(url) => Err(refuse(
            ErrorCode::Conflict,
            boards::moved_message(&conn.alias, &url),
        )),
    }
}

fn agent_named(core: &Core, name: &str) -> Result<crate::store::Agent, Refusal> {
    // `owner/name` in the caller's own namespace, or the bare name
    let name = name.rsplit('/').next().unwrap_or(name);
    let normalized = normalize_name(name)
        .ok_or_else(|| refuse(ErrorCode::BadRequest, format!("invalid name '{name}'")))?;
    core.local
        .with_conn(|tx| tx.agent_by_name(core.principal.user_id, &normalized))
        .map_err(|e| refuse(ErrorCode::Internal, e.to_string()))?
        .ok_or_else(|| {
            refuse(
                ErrorCode::NotFound,
                format!("no agent '{normalized}' on the local board"),
            )
        })
}

/// A pending rename on `alias` to `name` by another agent than `agent_id`: its destination is
/// reserved until it settles (the board may already hold the mailbox under that name).
fn reserved_by_rename(
    tx: &crate::store::sqlite::SqliteTx,
    alias: &str,
    name: &str,
    agent_id: &str,
) -> anyhow::Result<Option<BoardOp>> {
    Ok(tx.pending_ops(Some(alias))?.into_iter().find(|o| {
        o.kind == BoardOpKind::Rename
            && o.request["name"].as_str() == Some(name)
            && o.agent_id.as_deref() != Some(agent_id)
    }))
}

fn reserved_refusal(name: &str, alias: &str, op: &BoardOp) -> Refusal {
    refuse(
        ErrorCode::Conflict,
        format!(
            "{name} on {alias} is reserved by a pending rename (op {}); it completes when {alias} is reachable",
            op.op_id
        ),
    )
}

fn pending_refusal(name: &str, alias: &str, op: &BoardOp) -> Refusal {
    refuse(
        ErrorCode::Conflict,
        format!(
            "{name} has a pending {} on {alias} (op {}); it completes when {alias} is reachable",
            op.kind.as_str(),
            op.op_id
        ),
    )
}

/// `daemon.publish {agent, board, as?, take?}`: any caller on this host's socket (the human, or
/// an agent the human told to); the daemon log names who ran it.
pub async fn publish(core: &Arc<Core>, req: &Request) -> Result<Value, Refusal> {
    let conn = board_of(core, req)?;
    usable(&conn)?;
    let alias = conn.alias.clone();
    let name = req
        .body
        .get("agent")
        .and_then(Value::as_str)
        .ok_or_else(|| refuse(ErrorCode::BadRequest, "missing string field 'agent'"))?;
    let agent = agent_named(core, name)?;
    let shared = match req
        .body
        .get("name")
        .or(req.body.get("as"))
        .and_then(Value::as_str)
    {
        Some(s) => normalize_name(s)
            .ok_or_else(|| refuse(ErrorCode::BadRequest, format!("invalid name '{s}'")))?,
        None => agent.name.clone(),
    };
    let take = req
        .body
        .get("take")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if agent
        .address
        .as_ref()
        .is_some_and(|a| a.kind == Kind::Human)
    {
        return Err(refuse(
            ErrorCode::Forbidden,
            format!(
                "{} is a human name: humans are not published on {alias}; the board keeps your human name there, and \
                 your agents page you on Slack",
                agent.name
            ),
        ));
    }
    let now = iso_from_ms(now_ms());
    let op = BoardOp {
        op_id: new_ulid(),
        board: alias.clone(),
        kind: BoardOpKind::Publish,
        agent_id: Some(agent.id.clone()),
        request: serde_json::to_value(PublishBody {
            name: shared.clone(),
            human: false,
            take,
            kind: local_kind(&agent),
        })
        .unwrap_or_default(),
        state: BoardOpState::Pending,
        result: None,
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    let existing = core
        .local_tx(|tx| {
            if let Some(pending) = tx.pending_op_for(&alias, &agent.id)? {
                return Ok(Err(pending_refusal(&agent.name, &alias, &pending)));
            }
            match tx.publication(&alias, &agent.id)? {
                Some(p) if p.state == PublicationState::Published && p.shared_name == shared => {
                    return Ok(Ok(Some(p)));
                }
                Some(p) => {
                    return Ok(Err(refuse(
                        ErrorCode::Conflict,
                        format!(
                            "{} is published on {alias} as {}; unpublish first",
                            agent.name, p.shared_name
                        ),
                    )));
                }
                None => {}
            }
            if let Some(other) = tx.publication_by_name(&alias, &shared)? {
                let holder = tx
                    .agent_by_id(&other.agent_id)?
                    .map(|a| a.name)
                    .unwrap_or(other.agent_id);
                return Ok(Err(refuse(
                    ErrorCode::Conflict,
                    format!("{shared} on {alias} is already published for {holder}"),
                )));
            }
            if let Some(rename) = reserved_by_rename(tx, &alias, &shared, &agent.id)? {
                return Ok(Err(reserved_refusal(&shared, &alias, &rename)));
            }
            tx.insert_op(&op)?;
            tx.insert_publication(&Publication {
                board: alias.clone(),
                agent_id: agent.id.clone(),
                shared_name: shared.clone(),
                mailbox_id: None,
                route_generation: None,
                state: PublicationState::Publishing,
                updated_at: now.clone(),
                kind: None,
            })?;
            Ok(Ok(None))
        })
        .map_err(internal)??;
    if let Some(p) = existing {
        if let Some(kind) = local_kind(&agent)
            && p.kind.as_deref() != Some(kind.as_str())
        {
            sync_kind(core, &conn, &p, kind).await;
        }
        return Ok(
            json!({"board": alias, "agent": agent.name, "name": p.shared_name, "state": "published", "owner": conn.owner(),
                         "mailbox_id": p.mailbox_id, "route_generation": p.route_generation, "unchanged": true}),
        );
    }
    tracing::info!(
        board = alias,
        agent = agent.name,
        name = shared,
        op = op.op_id,
        by = caller(core, req),
        "publish"
    );
    let _sending = conn.sending(&op.op_id);
    let outcome = board::send_op(&conn, &op, wait(core)).await;
    let state = board::finish_op(core, &conn, &op, outcome)?;
    let p = board::publication_of(core, &alias, &agent.id);
    Ok(
        json!({"board": alias, "agent": agent.name, "name": shared, "state": state, "op_id": op.op_id,
              "owner": conn.owner(),
              "mailbox_id": p.as_ref().and_then(|p| p.mailbox_id.clone()),
              "route_generation": p.as_ref().and_then(|p| p.route_generation)}),
    )
}

/// One pass per board connect: syncs the kind of every publication on the board whose
/// acknowledged kind is unset or differs from its local row's, so names published before kinds
/// existed show theirs without a publish.
pub(super) async fn sync_kinds(core: Arc<Core>, conn: Arc<BoardConn>) {
    let due = core.local_tx(|tx| {
        let mut due = Vec::new();
        for p in tx.publications(Some(&conn.alias))? {
            if p.state != PublicationState::Published {
                continue;
            }
            if let Some(kind) = tx.agent_by_id(&p.agent_id)?.as_ref().and_then(local_kind)
                && p.kind.as_deref() != Some(kind.as_str())
            {
                due.push((p, kind));
            }
        }
        Ok(due)
    });
    match due {
        Ok(due) => {
            for (p, kind) in due {
                sync_kind(&core, &conn, &p, kind).await;
            }
        }
        Err(e) => tracing::warn!(board = conn.alias, "kinds not synced: {e:#}"),
    }
}

/// The kind a local row is published with: its actor kind, else its address kind.
fn local_kind(agent: &crate::store::Agent) -> Option<PublishedKind> {
    agent.shown_kind().and_then(PublishedKind::parse)
}

/// Sends the kind of a publication the board has not acknowledged it for, as a publish the board
/// answers without a binding change; recorded when the answer carries it, else the next publish
/// sends it again.
async fn sync_kind(core: &Core, conn: &BoardConn, p: &Publication, kind: PublishedKind) {
    // under the rename lock and from a fresh read: a name a rename settled or still moves away
    // from is never published again
    let _held = conn.renames.lock().await;
    let current = core.local_tx(|tx| {
        let pending = tx.pending_op_for(&p.board, &p.agent_id)?.is_some();
        Ok(tx
            .publication(&p.board, &p.agent_id)?
            .filter(|now| !pending && now.state == PublicationState::Published)
            .filter(|now| now.shared_name == p.shared_name && now.mailbox_id == p.mailbox_id))
    });
    let p = match current {
        Ok(Some(now)) => now,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(board = conn.alias, "kind not synced: {e:#}");
            return;
        }
    };
    let p = &p;
    let body = PublishBody {
        name: p.shared_name.clone(),
        human: false,
        take: false,
        kind: Some(kind),
    };
    let request = json!({"op": op::MAILBOX_PUBLISH, "body": body, "idempotency_key": new_ulid()});
    let acknowledged = match conn.call_ordered(request, wait(core)).await {
        Ok((r, _)) if r.ok => r
            .result
            .and_then(|v| serde_json::from_value::<Published>(v).ok())
            .and_then(|a| a.kind),
        Ok((r, _)) => {
            let why = r.error.map(|e| e.message).unwrap_or_default();
            tracing::warn!(
                board = conn.alias,
                name = p.shared_name,
                "kind not synced: {why}"
            );
            None
        }
        Err(why) => {
            tracing::warn!(
                board = conn.alias,
                name = p.shared_name,
                "kind not synced: {why}"
            );
            None
        }
    };
    if let Some(kind) = acknowledged
        && let Err(e) =
            core.local_tx(|tx| Ok(tx.set_publication_kind(&p.board, &p.agent_id, kind.as_str())?))
    {
        tracing::warn!(board = conn.alias, "kind not recorded: {e:#}");
    }
}

fn wait(core: &Core) -> std::time::Duration {
    core.mux
        .tuning
        .call_timeout
        .min(std::time::Duration::from_secs(10))
}

/// `daemon.unpublish {agent, board}`: any caller on this host's socket; logged like publish.
pub async fn unpublish(core: &Arc<Core>, req: &Request) -> Result<Value, Refusal> {
    let conn = board_of(core, req)?;
    usable(&conn)?;
    let alias = conn.alias.clone();
    let name = req
        .body
        .get("agent")
        .and_then(Value::as_str)
        .ok_or_else(|| refuse(ErrorCode::BadRequest, "missing string field 'agent'"))?;
    let agent = agent_named(core, name)?;
    let now = iso_from_ms(now_ms());
    let op = core
        .local_tx(|tx| {
            if let Some(pending) = tx.pending_op_for(&alias, &agent.id)? {
                return Ok(Err(pending_refusal(&agent.name, &alias, &pending)));
            }
            let Some(p) = tx.publication(&alias, &agent.id)? else {
                return Ok(Err(refuse(
                    ErrorCode::NotFound,
                    format!("{} is not published on {alias}", agent.name),
                )));
            };
            let (Some(mailbox_id), Some(generation)) = (p.mailbox_id.clone(), p.route_generation)
            else {
                return Ok(Err(refuse(
                    ErrorCode::Conflict,
                    format!("{} is still publishing on {alias}", agent.name),
                )));
            };
            let op = BoardOp {
                op_id: new_ulid(),
                board: alias.clone(),
                kind: BoardOpKind::Unpublish,
                agent_id: Some(agent.id.clone()),
                request: serde_json::to_value(UnpublishBody {
                    mailbox_id: mailbox_id.clone(),
                    expected_generation: generation,
                })
                .unwrap_or_default(),
                state: BoardOpState::Pending,
                result: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            tx.insert_op(&op)?;
            tx.update_publication(
                &alias,
                &agent.id,
                Some((&mailbox_id, generation)),
                PublicationState::Unpublishing,
                &now,
            )?;
            Ok(Ok(op))
        })
        .map_err(internal)??;
    tracing::info!(
        board = alias,
        agent = agent.name,
        op = op.op_id,
        by = caller(core, req),
        "unpublish"
    );
    let _sending = conn.sending(&op.op_id);
    let outcome = board::send_op(&conn, &op, wait(core)).await;
    let state = board::finish_op(core, &conn, &op, outcome)?;
    Ok(json!({"board": alias, "agent": agent.name, "state": state, "op_id": op.op_id}))
}

/// `daemon.rename {agent, name, board}`: renames the local agent's publication on the board in
/// place (`mailbox.rename`), so its mailbox keeps its id, inbox, history and channels. The agent
/// is named by its current local name and its publication found by the agent's id. Recorded as a
/// board op before the first call and resumed with the same key; logged like publish.
pub async fn rename(core: &Arc<Core>, req: &Request) -> Result<Value, Refusal> {
    let conn = board_of(core, req)?;
    usable(&conn)?;
    let alias = conn.alias.clone();
    let field = |k: &str| {
        req.body
            .get(k)
            .and_then(Value::as_str)
            .ok_or_else(|| refuse(ErrorCode::BadRequest, format!("missing string field '{k}'")))
    };
    let agent = agent_named(core, field("agent")?)?;
    let raw = field("name")?;
    let name = raw.rsplit('/').next().unwrap_or(raw);
    let name = normalize_name(name)
        .ok_or_else(|| refuse(ErrorCode::BadRequest, format!("invalid name '{name}'")))?;
    let _held = conn.renames.lock().await;
    let now = iso_from_ms(now_ms());
    let op = core
        .local_tx(|tx| {
            if let Some(pending) = tx.pending_op_for(&alias, &agent.id)? {
                return Ok(Err(pending_refusal(&agent.name, &alias, &pending)));
            }
            let Some(p) = tx.publication(&alias, &agent.id)? else {
                return Ok(Err(refuse(
                    ErrorCode::NotFound,
                    format!("{} is not published on {alias}", agent.name),
                )));
            };
            let (Some(mailbox_id), Some(generation), PublicationState::Published) =
                (p.mailbox_id.clone(), p.route_generation, p.state)
            else {
                return Ok(Err(refuse(
                    ErrorCode::Conflict,
                    format!("{} is still {} on {alias}", agent.name, p.state.as_str()),
                )));
            };
            if let Some(other) = tx.publication_by_name(&alias, &name)?
                && other.agent_id != agent.id
            {
                return Ok(Err(refuse(
                    ErrorCode::Conflict,
                    format!("{name} on {alias} is already published for another agent"),
                )));
            }
            if let Some(rename) = reserved_by_rename(tx, &alias, &name, &agent.id)? {
                return Ok(Err(reserved_refusal(&name, &alias, &rename)));
            }
            let op = BoardOp {
                op_id: new_ulid(),
                board: alias.clone(),
                kind: BoardOpKind::Rename,
                agent_id: Some(agent.id.clone()),
                request: serde_json::to_value(RenameBody {
                    mailbox_id,
                    expected_generation: generation,
                    name: name.clone(),
                })
                .unwrap_or_default(),
                state: BoardOpState::Pending,
                result: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            tx.insert_op(&op)?;
            Ok(Ok(op))
        })
        .map_err(internal)??;
    tracing::info!(
        board = alias,
        agent = agent.name,
        name,
        op = op.op_id,
        by = caller(core, req),
        "rename"
    );
    let _sending = conn.sending(&op.op_id);
    let outcome = board::send_op(&conn, &op, wait(core)).await;
    let state = board::finish_op(core, &conn, &op, outcome)?;
    let p = board::publication_of(core, &alias, &agent.id);
    Ok(
        json!({"board": alias, "agent": agent.name, "name": name, "state": state, "op_id": op.op_id,
              "owner": conn.owner(),
              "mailbox_id": p.as_ref().and_then(|p| p.mailbox_id.clone()),
              "route_generation": p.as_ref().and_then(|p| p.route_generation)}),
    )
}

/// `board.list {}`: the local board and every enrolled board with its live state.
pub fn list(core: &Core) -> Result<Value, Refusal> {
    let default = core.default_board();
    let pubs = core
        .local_tx(|tx| Ok(tx.publications(None)?))
        .map_err(internal)?;
    let ops = core
        .local_tx(|tx| Ok(tx.pending_ops(None)?))
        .map_err(internal)?;
    let agents = core
        .local
        .with_conn(|tx| tx.count_bound_agents())
        .unwrap_or_default();
    let mut rows = vec![
        json!({"board": LOCAL_BOARD, "path": core.db_path.display().to_string(), "agents": agents,
                               "default": default == LOCAL_BOARD, "state": "local"}),
    ];
    for conn in core.boards() {
        let published: Vec<Value> = pubs
            .iter()
            .filter(|p| p.board == conn.alias)
            .map(|p| {
                let agent = core.local.with_conn(|tx| tx.agent_by_id(&p.agent_id)).ok().flatten().map(|a| a.name).unwrap_or_default();
                json!({"agent": agent, "name": format!("{}/{}", conn.owner(), p.shared_name), "state": p.state.as_str()})
            })
            .collect();
        rows.push(json!({
            "board": conn.alias,
            "server": conn.config.as_ref().map(|c| c.server.clone()),
            "host": conn.host(),
            "owner": conn.owner(),
            "state": core.board_state(&conn),
            "default": default == conn.alias,
            "published": published,
            "pending_ops": ops.iter().filter(|o| o.board == conn.alias).map(|o| json!({"op_id": o.op_id, "kind": o.kind.as_str()})).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({"boards": rows}))
}

/// `board.forget` (alias in the envelope): human only; never touches the server.
pub fn forget(core: &Arc<Core>, req: &Request) -> Result<Value, Refusal> {
    require_human(core, req, "a board's configuration")?;
    // no reload reopens the board between its removal and its file's
    let _one = core.reloads.lock().unwrap_or_else(|p| p.into_inner());
    let conn = board_of(core, req)?;
    let alias = conn.alias.clone();
    // From here no late answer applies to this board and nothing starts it again.
    conn.forgotten
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // A default that names this board would point bare names nowhere: it goes back to the
    // local board first, and the answer says so.
    let default_reset = core.default_board() == alias;
    if default_reset {
        let config = &core.config_dir;
        boards::write_default(
            &config.join("default-board"),
            &config.join("boards"),
            LOCAL_BOARD,
        )
        .map_err(internal)?;
    }
    conn.shutdown();
    core.mux.remove_board(&alias);
    core.remove_board(&alias);
    let (publications, ops) = core
        .local_tx(|tx| Ok(tx.forget_board(&alias)?))
        .map_err(internal)?;
    let file = boards::forget_in(&core.config_dir, &alias).map_err(internal)?;
    Ok(
        json!({"board": alias, "file_removed": file, "publications_removed": publications, "ops_removed": ops,
              "default_reset": default_reset, "default": core.default_board()}),
    )
}

/// `board.reload` (alias in the envelope): re-reads the board's file and reconnects with it.
/// Any caller on this host's socket: it only reads a file the caller could write.
pub fn reload(core: &Arc<Core>, req: &Request) -> Result<Value, Refusal> {
    let alias = req
        .board
        .clone()
        .filter(|a| a != LOCAL_BOARD && boards::is_alias(a))
        .ok_or_else(|| refuse(ErrorCode::BadRequest, "name the shared board to reload"))?;
    let state = match super::reload_board(core, &alias, None) {
        Ok(super::Reloaded::Opened) => "opened",
        Ok(super::Reloaded::Replaced) => "reloaded",
        Ok(super::Reloaded::Unchanged) => "unchanged",
        Err(e) => return Err(refuse(ErrorCode::NotFound, format!("{alias}: {e:#}"))),
    };
    Ok(json!({"board": alias, "state": state}))
}

/// `host.migrate_preview` (alias in the envelope): the board's read-only preview, over HTTPS.
pub async fn migrate_preview(core: &Arc<Core>, req: &Request) -> Result<Value, Refusal> {
    let conn = board_of(core, req)?;
    let resp = board::rpc(
        &conn,
        json!({"op": op::HOST_MIGRATE_PREVIEW, "body": {}}),
        core.mux.tuning.call_timeout,
    )
    .await
    .map_err(|why| refuse(ErrorCode::Internal, why))?;
    match (resp.result, resp.error) {
        (Some(r), None) => Ok(r),
        (_, Some(e)) => Err(refuse(e.code, format!("{}: {}", conn.alias, e.message))),
        _ => Err(refuse(ErrorCode::Internal, "empty response")),
    }
}

/// `host.migrate_v2 {publish: [agent_id]}` (alias in the envelope): any caller on this host's
/// socket, logged with the published list. Writes the op,
/// applies it on the board over HTTPS, applies the manifest locally, then connects. Answers the
/// manifest with the local conflicts; an op the board did not answer stays pending (an error).
pub async fn migrate(core: &Arc<Core>, req: &Request) -> Result<Value, Refusal> {
    let conn = board_of(core, req)?;
    let alias = conn.alias.clone();
    let publish: Vec<String> = req
        .body
        .get("publish")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let now = iso_from_ms(now_ms());
    let op = core
        .local_tx(|tx| {
            if let Some(existing) = tx.migrate_op(&alias)? {
                return Ok(existing);
            }
            let op = BoardOp {
                op_id: new_ulid(),
                board: alias.clone(),
                kind: BoardOpKind::Migrate,
                agent_id: None,
                request: serde_json::to_value(MigrateBody { publish }).unwrap_or_default(),
                state: BoardOpState::Pending,
                result: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            tx.insert_op(&op)?;
            Ok(op)
        })
        .map_err(internal)?;
    tracing::info!(board = alias, op = op.op_id, publish = %op.request["publish"], by = caller(core, req), "migrate");
    if op.state == BoardOpState::Done {
        return migrated(core, &conn, &op.op_id);
    }
    let outcome = board::send_op(&conn, &op, core.mux.tuning.call_timeout).await;
    if let OpOutcome::Pending(why) = &outcome {
        return Err(refuse(
            ErrorCode::Internal,
            format!(
                "{alias}: the switch is pending (op {}): {why}; the daemon resumes it when {alias} answers",
                op.op_id
            ),
        ));
    }
    board::finish_op(core, &conn, &op, outcome)?;
    migrated(core, &conn, &op.op_id)
}

/// A done migration's answer: the board's manifest, the local conflicts, and the connection
/// started.
fn migrated(core: &Arc<Core>, conn: &Arc<BoardConn>, op_id: &str) -> Result<Value, Refusal> {
    if conn.status() == Status::NotMigrated {
        board::start(core, conn);
    }
    let stored = core
        .local_tx(|tx| Ok(tx.op(op_id)?))
        .map_err(internal)?
        .and_then(|o| o.result)
        .unwrap_or_default();
    let mut out = stored["manifest"].clone();
    if !out.is_object() {
        out = json!({"bindings": []});
    }
    out["conflicts"] = stored["conflicts"].clone();
    out["moved"] = stored["moved"].clone();
    out["board"] = json!(conn.alias);
    out["op_id"] = json!(op_id);
    Ok(out)
}

/// `board.info` (alias in the envelope): the board's answer over HTTPS, before or after the
/// migration. A board that reports this host `mailbox_only` counts as migrated here too (a
/// re-enrollment after `conde boards --forget`), and its connection starts; a local migrate op
/// still pending (an answer lost, or an apply refused) is finished first.
pub async fn board_info(core: &Arc<Core>, req: &Request) -> Result<Value, Refusal> {
    let conn = board_of(core, req)?;
    let info = board::fetch_info(&conn, core.mux.tuning.call_timeout)
        .await
        .map_err(|why| refuse(ErrorCode::Internal, why))?;
    if info.mailbox_only {
        let pending = core
            .local_tx(|tx| Ok(tx.migrate_op(&conn.alias)?))
            .map_err(internal)?
            .filter(|o| o.state == BoardOpState::Pending);
        let mut answer =
            serde_json::to_value(&info).map_err(|e| refuse(ErrorCode::Internal, e.to_string()))?;
        if let Some(op) = pending {
            let outcome = board::send_op(&conn, &op, core.mux.tuning.call_timeout).await;
            finish_pending(core, &conn, &op, outcome, &mut answer)?;
        }
        board::adopt_migrated(core, &conn).map_err(internal)?;
        return Ok(answer);
    }
    serde_json::to_value(&info).map_err(|e| refuse(ErrorCode::Internal, e.to_string()))
}

/// Finishes a pending migrate op on the board's answer; `info` then carries the switch's result
/// (manifest, conflicts, moved) under `migration`, for setup to print.
pub(crate) fn finish_pending(
    core: &Arc<Core>,
    conn: &Arc<BoardConn>,
    op: &BoardOp,
    outcome: OpOutcome,
    info: &mut Value,
) -> Result<(), Refusal> {
    if let OpOutcome::Pending(why) = &outcome {
        return Err(refuse(
            ErrorCode::Internal,
            format!(
                "{}: the switch is pending (op {}): {why}",
                conn.alias, op.op_id
            ),
        ));
    }
    board::finish_op(core, conn, op, outcome)?;
    info["migration"] = migrated(core, conn, &op.op_id)?;
    Ok(())
}

/// The local apply of a migration manifest, in one transaction (idempotent): every former
/// binding is registered locally at its address with its pin, unless the local name is bound
/// to another live session (a conflict, kept and listed); published rows become publications.
/// A session that holds another local name gives it up when that name is neither pinned,
/// published nor in the manifest (its row and history stay, unbound; listed as moved);
/// otherwise the apply refuses before any write, naming the command that frees the session.
pub fn apply_manifest(
    core: &Core,
    conn: &BoardConn,
    op: &BoardOp,
    result: &Value,
) -> Result<String, Refusal> {
    let manifest: Manifest = serde_json::from_value(result.clone()).map_err(|e| {
        refuse(
            ErrorCode::Internal,
            format!(
                "{}: the migration answer is not a manifest: {e}",
                conn.alias
            ),
        )
    })?;
    let alias = &conn.alias;
    let host = core.principal.host.clone();
    let owner = core.principal.user_id;
    let now = iso_from_ms(now_ms());
    let live = |a: &Address| core.live(a);
    let rows: Vec<(String, Option<Address>, &ManifestRow)> = manifest
        .bindings
        .iter()
        .filter_map(|row| {
            let name = normalize_name(&row.name)?;
            let former = Address::parse_v1(&row.address, &host)
                .ok()
                .map(|a| Address::new(a.kind, &a.target, &host));
            Some((name, former, row))
        })
        .collect();
    let applied = core.local_tx(|tx| {
        // Only for the board's own pending op: a forgotten board's late answer applies nothing.
        if conn.forgotten.load(std::sync::atomic::Ordering::SeqCst)
            || tx.op(&op.op_id)?.is_none_or(|o| o.state != BoardOpState::Pending)
        {
            return Ok(Ok(false));
        }
        // Where each manifest name ends: its former address, or its current binding when that
        // is another live session (a conflict).
        let mut conflicts = Vec::new();
        let mut ends: Vec<(String, Option<Address>)> = Vec::new();
        for (name, former, _) in &rows {
            let current = tx.agent_by_name(owner, name)?.and_then(|a| a.address);
            ends.push((name.clone(), match (&current, former) {
                (Some(c), Some(f)) if c != f && live(c) => {
                    conflicts.push(json!({"name": name, "address": f.to_string(), "local": c.to_string()}));
                    current
                }
                (_, Some(f)) => Some(f.clone()),
                _ => current,
            }));
        }
        // Another local name at a session a manifest name ends at: moved off when free to go,
        // else the whole apply is refused.
        let publications = tx.publications(None)?;
        let mut moved = Vec::new();
        let mut blocked = Vec::new();
        for (name, end) in &ends {
            let Some(at) = end else { continue };
            for other in tx.agents_at_address(owner, at)? {
                if other.name == *name || moved.iter().any(|(id, _): &(String, Value)| *id == other.id) {
                    continue;
                }
                let listed = ends.iter().find(|(n, _)| *n == other.name);
                if listed.is_some_and(|(_, e)| e.as_ref() != Some(at)) {
                    continue; // a manifest name that moves elsewhere itself
                }
                let published: Vec<&str> =
                    publications.iter().filter(|p| p.agent_id == other.id).map(|p| p.board.as_str()).collect();
                let why = if other.pinned.is_some() {
                    Some("pinned".to_string())
                } else if !published.is_empty() {
                    Some(format!("published on {}", published.join(", ")))
                } else if listed.is_some() {
                    Some(format!("also a name of this host on {alias}"))
                } else {
                    None
                };
                match why {
                    None => moved.push((other.id.clone(), json!({"name": other.name, "to": name, "address": at.to_string()}))),
                    Some(why) => {
                        let unpin = if other.pinned.is_some() { format!("conde unpin {} && ", other.name) } else { String::new() };
                        blocked.push(format!(
                            "session {at} already holds the local name {} ({why}), where {alias} had {name}; free it with: \
                             {unpin}conde unregister {} --if-address {at}",
                            other.name, other.name
                        ));
                    }
                }
            }
        }
        if !blocked.is_empty() {
            return Ok(Err(refuse(
                ErrorCode::Conflict,
                format!("{alias}: the switch is not applied on this host (nothing changed here): {}", blocked.join("; ")),
            )));
        }
        for (id, _) in &moved {
            tx.set_binding(id, None)?;
        }
        for ((name, _, row), (_, end)) in rows.iter().zip(&ends) {
            let agent = match tx.agent_by_name(owner, name)? {
                Some(a) => a,
                None => {
                    tx.insert_agent(&new_ulid(), owner, name)?;
                    tx.agent_by_name(owner, name)?.ok_or_else(|| anyhow::anyhow!("agent {name} not created"))?
                }
            };
            if agent.address != *end {
                tx.set_binding(&agent.id, end.as_ref())?;
            }
            if agent.pinned.is_none()
                && let Some(pin) = &row.pin
            {
                tx.set_pin(&agent.id, Some(pin))?;
            }
            if let Some(route) = &row.published {
                let publication = Publication {
                    board: alias.clone(),
                    agent_id: agent.id.clone(),
                    shared_name: name.clone(),
                    mailbox_id: Some(route.mailbox_id.clone()),
                    route_generation: Some(route.route_generation),
                    state: PublicationState::Published,
                    updated_at: now.clone(),
                    kind: None,
                };
                if tx.publication(alias, &agent.id)?.is_some() {
                    tx.update_publication(alias, &agent.id, Some((&route.mailbox_id, route.route_generation)), PublicationState::Published, &now)?;
                } else {
                    tx.insert_publication(&publication)?;
                }
            }
        }
        let moved: Vec<Value> = moved.into_iter().map(|(_, m)| m).collect();
        let stored = json!({"manifest": result, "conflicts": conflicts, "moved": moved});
        tx.finish_op(&op.op_id, BoardOpState::Done, Some(&stored), &now)?;
        Ok(Ok(true))
    })
    .map_err(internal)??;
    Ok(if applied { "migrated" } else { "forgotten" }.into())
}
