//! The real binary: `conde daemon` on a temp socket and board, driven by the
//! CLI under fake harness parents (a process named `codex`, `claude` or `agy`).

mod os;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_conde");

struct Daemon {
    root: PathBuf,
    child: Option<Child>,
}

impl Daemon {
    fn root() -> PathBuf {
        let root =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("e2e-{}", conde::util::new_ulid()));
        for harness in ["codex", "claude", "agy"] {
            os::harness(&root.join("bin"), harness);
        }
        root
    }

    fn start() -> Daemon {
        let mut d = Daemon {
            root: Daemon::root(),
            child: None,
        };
        let log = std::fs::File::create(d.root.join("daemon.log")).unwrap();
        let child = d
            .base(&mut Command::new(BIN))
            .args(["daemon", "--interval", "0.1"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        d.child = Some(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !os::answers(&d.sock()) {
            assert!(
                Instant::now() < deadline,
                "daemon did not come up: {}",
                d.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        d
    }

    fn sock(&self) -> PathBuf {
        os::socket_in(&self.root)
    }

    /// A clean environment: no inherited harness markers, temp board only.
    fn base<'c>(&self, cmd: &'c mut Command) -> &'c mut Command {
        // An empty PATH: a codex delivery must never start the real codex.
        os::clear_env(cmd).env("PATH", self.root.join("nopath"));
        os::user_home(cmd, "tester", &self.root)
            .env("CONDE_DATA", self.root.join("data"))
            .env("CONDE_SOCK", self.sock())
            .env("CONDE_HOST", "testhost")
    }

    /// Run the CLI, optionally beneath a fake harness process.
    fn conde(&self, harness: Option<&str>, env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut cmd = match harness {
            Some(h) => os::under(&os::harness_file(&self.root.join("bin"), h), BIN),
            None => Command::new(BIN),
        };
        self.base(&mut cmd)
            .envs(env.iter().copied())
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, harness: Option<&str>, env: &[(&str, &str)], args: &[&str]) -> String {
        let out = self.conde(harness, env, args);
        assert!(
            out.status.success(),
            "conde {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
    }

    fn wait_log(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.log().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "daemon log never showed {needle:?}:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const ALICE: &[(&str, &str)] = &[
    ("CODEX_THREAD_ID", "t-alice"),
    ("CLAUDE_CODE_SESSION_ID", "inherited-noise"),
];
const BOB: &[(&str, &str)] = &[("CODEX_THREAD_ID", "t-bob")];

#[test]
fn dm_and_channel_mention_end_to_end() {
    let d = Daemon::start();
    let codex = Some("codex");
    assert_eq!(
        d.ok(codex, ALICE, &["register", "alice"]),
        "registered tester/alice on the local board (codex:t-alice@testhost)\n"
    );
    assert_eq!(
        d.ok(codex, BOB, &["register", "Bob"]),
        "registered tester/bob on the local board (codex:t-bob@testhost)\n"
    );
    assert_eq!(
        d.ok(codex, ALICE, &["whoami"]),
        "tester/alice (local, codex:t-alice@testhost)\n"
    );

    // DM: send, push, inbox, read, receipt
    let out = d.ok(codex, ALICE, &["send", "bob", "hello bob\nline two"]);
    let id = out
        .strip_prefix("queued ")
        .and_then(|s| s.strip_suffix(" to tester/bob\n"))
        .expect(&out)
        .to_string();
    d.wait_log(&format!(
        "conde: new message {id} from tester/alice. Read it with: conde read {id}"
    ));
    assert!(d.log().contains("codex:t-bob@testhost"));
    let inbox = d.ok(codex, BOB, &["inbox"]);
    assert!(
        inbox.starts_with(&format!("local\tdm\t{id}\ttester/alice\t20")),
        "{inbox}"
    );
    assert!(inbox.ends_with("\thello bob\n"), "{inbox}");
    let read = d.ok(codex, BOB, &["read", &id]);
    assert!(
        read.starts_with(&format!("=== {id}\nFrom: tester/alice\nTo: tester/bob\n")),
        "{read}"
    );
    assert!(read.ends_with("\nhello bob\nline two\n"), "{read}");
    let sent = d.ok(codex, ALICE, &["sent"]);
    assert!(
        sent.starts_with(&format!("local  {id}  tester/bob  read 20")),
        "{sent}"
    );

    // channel with a mention
    assert_eq!(
        d.ok(codex, ALICE, &["create", "#dev"]),
        "created #dev (you are a member)\n"
    );
    assert!(
        d.ok(codex, ALICE, &["invite", "bob", "#dev"])
            .starts_with("invited tester/bob to #dev")
    );
    let out = d.ok(codex, BOB, &["send", "#dev", "@alice please review"]);
    let post = out
        .strip_prefix("queued ")
        .and_then(|s| s.strip_suffix(" to #dev\n"))
        .expect(&out)
        .to_string();
    d.wait_log(&format!(
        "conde: you were mentioned in #dev by tester/bob (message {post})"
    ));
    let inbox = d.ok(codex, ALICE, &["inbox"]);
    assert!(
        inbox.starts_with(&format!("local\t#dev\t{post}\ttester/bob\t")),
        "{inbox}"
    );
    let read = d.ok(codex, ALICE, &["read", "#dev"]);
    assert!(read.starts_with("--- #dev\n"), "{read}");
    assert!(read.contains("@alice please review"), "{read}");
    assert_eq!(
        d.ok(codex, ALICE, &["members", "#dev"]),
        "tester/alice\tup to date\ntester/bob\t2 behind\n"
    );

    // reactions toggle, search
    assert_eq!(
        d.ok(codex, ALICE, &["react", &post]),
        format!("reacted 👍 to {post} in #dev\n")
    );
    assert!(
        d.ok(codex, ALICE, &["show", &post])
            .contains("Reaction: 👍 tester/alice\n")
    );
    assert_eq!(
        d.ok(codex, ALICE, &["react", &post]),
        format!("removed 👍 from {post} in #dev\n")
    );
    let hits = d.ok(codex, BOB, &["search", "REVIEW"]);
    assert!(
        hits.starts_with(&format!("local\t#dev\t{post}\ttester/bob\t")),
        "{hits}"
    );

    // attachments travel inline and come back byte for byte
    let src = d.root.join("note.txt");
    std::fs::write(&src, "attached bytes").unwrap();
    d.ok(
        codex,
        ALICE,
        &["send", "bob", "see file", "--attach", src.to_str().unwrap()],
    );
    let read = d.ok(codex, BOB, &["read"]);
    let att = read
        .lines()
        .find_map(|l| l.split("conde attachment ").nth(1))
        .expect(&read)
        .trim_end_matches(')')
        .to_string();
    let outdir = d.root.join("out");
    std::fs::create_dir(&outdir).unwrap();
    d.ok(
        codex,
        BOB,
        &["attachment", &att, "--out", outdir.to_str().unwrap()],
    );
    assert_eq!(
        std::fs::read_to_string(outdir.join("note.txt")).unwrap(),
        "attached bytes"
    );

    // the board file is the server's: 0700 data dir, 0600 socket (on Windows the pipe's DACL)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(d.sock()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(d.root.join("data/conde.db").exists());
}

#[test]
fn identity_follows_the_nearest_harness() {
    let d = Daemon::start();
    let both = &[
        ("CODEX_THREAD_ID", "t-1"),
        ("CLAUDE_CODE_SESSION_ID", "s-1"),
    ];
    // under codex the codex marker wins; under claude the claude marker does
    assert!(
        d.ok(Some("codex"), both, &["register", "vegrehajtas.codex"])
            .ends_with(" on the local board (codex:t-1@testhost)\n")
    );
    assert!(
        d.ok(Some("claude"), both, &["register", "kond.dev.claude"])
            .ends_with(" on the local board (claude:s-1@testhost)\n")
    );
    assert_eq!(
        d.ok(Some("claude"), both, &["whoami"]),
        "tester/kond.dev.claude (local, claude:s-1@testhost)\n"
    );

    // a missing codex registration never falls back to the inherited claude one
    d.ok(Some("codex"), both, &["unregister", "vegrehajtas.codex"]);
    let out = d.conde(Some("codex"), both, &["whoami"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("codex:t-1"), "{err}");
    assert!(String::from_utf8_lossy(&out.stdout).is_empty());

    // a marker-less shell under a harness must not act as the human
    let out = d.conde(Some("codex"), &[], &["register", "krisz"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("refusing to act as the human"));

    // nor may a Codex child inherit its parent's Claude identity
    let out = d.conde(
        Some("codex"),
        &[("CLAUDE_CODE_SESSION_ID", "s-1")],
        &["whoami"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("marker is inherited"));

    // self-only registration
    let out = d.conde(
        Some("codex"),
        both,
        &["register", "overseer", "claude:4c064766-0000"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("self-only"));
}

#[test]
fn malformed_and_unknown_frames_get_error_responses() {
    let d = Daemon::start();
    let stream = conde::ipc::connect(&d.sock()).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut w = stream;
    let mut ask = |line: &str| -> serde_json::Value {
        w.write_all(line.as_bytes()).unwrap();
        let mut buf = String::new();
        reader.read_line(&mut buf).unwrap();
        serde_json::from_str(&buf).unwrap()
    };
    let r = ask("not json\n");
    assert_eq!(
        (r["ok"].as_bool(), r["error"]["code"].as_str()),
        (Some(false), Some("bad_request"))
    );
    let r = ask("{\"v\":1,\"type\":\"request\",\"request_id\":\"r1\",\"op\":\"nope\"}\n");
    assert_eq!(r["request_id"], "r1");
    assert_eq!(r["error"]["code"], "bad_request");
    let r = ask("{\"v\":1,\"type\":\"request\",\"request_id\":\"r2\",\"op\":\"bridge.claim\"}\n");
    assert_eq!(r["error"]["code"], "forbidden");
    let r = ask("{\"v\":1,\"type\":\"request\",\"request_id\":\"r3\",\"op\":\"channel.list\"}\n");
    assert_eq!(r["ok"], true);
    assert_eq!(r["type"], "response");
}

#[test]
fn second_daemon_refuses_a_live_socket_and_once_runs_a_pass() {
    let d = Daemon::start();
    let out = d
        .base(&mut Command::new(BIN))
        .args(["daemon"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("another conde daemon"));

    let fresh = Daemon {
        root: Daemon::root(),
        child: None,
    };
    let out = fresh
        .base(&mut Command::new(BIN))
        .args(["daemon", "--once"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fresh.root.join("data/conde.db").exists());
}

/// An Antigravity conversation: agy's lock held on it while open, and a stand-in for
/// `agy agentapi` that takes only the open process's token and notes the conversation, that
/// token and the text.
#[cfg(unix)]
struct Conversation<'d> {
    d: &'d Daemon,
    id: &'static str,
    token: &'static str,
    server: std::net::TcpListener,
    _open: std::fs::File,
}

#[cfg(unix)]
impl<'d> Conversation<'d> {
    fn open(d: &'d Daemon, id: &'static str, token: &'static str) -> Conversation<'d> {
        let exe = d.root.join("bin/agentapi");
        if !exe.exists() {
            // by another process: a file this one had open for writing may still be busy in a
            // child another test forks
            let script = format!(
                "#!/bin/sh\n[ \"$1 $2\" = 'agentapi send-message' ] || exit 2\n\
                 read -r now < '{}'\n[ \"$now\" = \"$ANTIGRAVITY_CSRF_TOKEN\" ] || exit 1\n\
                 printf '%s %s %s\\n' \"$3\" \"$ANTIGRAVITY_CSRF_TOKEN\" \"$4\" >> '{}'\n",
                d.root.join("agy-token").display(),
                d.root.join("delivered").display()
            );
            let made = Command::new("sh")
                .args(["-c", "printf %s \"$1\" > \"$0\" && chmod 755 \"$0\""])
                .arg(&exe)
                .arg(script)
                .status()
                .unwrap();
            assert!(made.success());
        }
        std::fs::write(d.root.join("agy-token"), format!("{token}\n")).unwrap();
        let presence = d.root.join(".gemini/antigravity-cli/presence");
        std::fs::create_dir_all(&presence).unwrap();
        let lock = std::fs::File::create(presence.join(format!("{id}.lock"))).unwrap();
        lock.lock().unwrap();
        Conversation {
            d,
            id,
            token,
            server: std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
            _open: lock,
        }
    }

    /// conde in the conversation's shell, which also inherited a Claude session's marker.
    fn ok(&self, args: &[&str]) -> String {
        let address = self.server.local_addr().unwrap().to_string();
        let exe = self.d.root.join("bin/agentapi");
        self.d.ok(
            Some("agy"),
            &[
                ("CLAUDE_CODE_SESSION_ID", "inherited-noise"),
                ("ANTIGRAVITY_CONVERSATION_ID", self.id),
                ("ANTIGRAVITY_ROOT_CONVERSATION_ID", self.id),
                ("ANTIGRAVITY_LS_ADDRESS", &address),
                ("ANTIGRAVITY_CSRF_TOKEN", self.token),
                ("ANTIGRAVITY_AGENTAPI_EXE", exe.to_str().unwrap()),
            ],
            args,
        )
    }

    /// A conde process that agy starts itself, which is told nothing but `input`.
    fn spawned(&self, arg: &str, input: serde_json::Value) -> String {
        let mut cmd = os::under(&os::harness_file(&self.d.root.join("bin"), "agy"), BIN);
        let mut child = self
            .d
            .base(&mut cmd)
            .arg(arg)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{input}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "conde {arg}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn hook(&self) -> String {
        let input = serde_json::json!({"conversationId": self.id, "rootConversationId": self.id});
        self.spawned("antigravity-hook", input)
    }
}

#[cfg(unix)]
impl Daemon {
    /// Waits for a line `agy agentapi` took.
    fn wait_delivered(&self, start: &str, id: &str) {
        // well below the 30 s delay after a failed attempt
        let deadline = Instant::now() + Duration::from_secs(10);
        let seen = || std::fs::read_to_string(self.root.join("delivered")).unwrap_or_default();
        while !seen()
            .lines()
            .any(|l| l.starts_with(start) && l.contains(id))
        {
            assert!(
                Instant::now() < deadline,
                "never delivered {id} to {start:?}:\n{}\n{}",
                seen(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The status and reason of every failed attempt.
    fn failed_attempts(&self) -> Vec<(String, Option<String>)> {
        use conde::store::{Mode, Store, sqlite::SqliteStore};
        let store = SqliteStore::open_read_only(&self.root.join("data/conde.db")).unwrap();
        let all = store.begin(Mode::Read).unwrap().attempts().unwrap();
        all.into_iter()
            .filter(|a| a.status == "failed")
            .map(|a| (a.status, a.reason))
            .collect()
    }

    fn send(&self, text: &str) -> String {
        let out = self.ok(Some("codex"), ALICE, &["send", "google-helper", text]);
        out.split(' ').nth(1).expect(&out).to_string()
    }

    /// Waits until `conde sent` shows `state` for the message.
    fn wait_sent(&self, id: &str, state: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let out = self.ok(Some("codex"), ALICE, &["sent"]);
            if out.lines().any(|l| l.contains(id) && l.contains(state)) {
                return;
            }
            assert!(Instant::now() < deadline, "{id} never {state:?}:\n{out}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(unix)]
#[test]
fn an_antigravity_conversation_is_reached_while_open_and_again_after_a_resume() {
    let d = Daemon::start();
    d.ok(Some("codex"), ALICE, &["register", "alice"]);
    let c1 = Conversation::open(&d, "c-1", "tok-first");
    assert_eq!(c1.hook(), "{}\n", "a conversation that does not use conde");
    assert_eq!(
        c1.ok(&["register", "google-helper"]),
        "registered tester/google-helper on the local board (antigravity:c-1@testhost)\n"
    );
    assert!(os::owner_only(&d.root.join("data/antigravity/c-1.json")));
    let doctor = c1.ok(&["doctor"]);
    assert!(
        doctor.contains("ok      antigravity: this conversation c-1 is open"),
        "{doctor}"
    );
    let first = d.send("while open");
    d.wait_delivered("c-1 tok-first conde: new message ", &first);
    d.wait_sent(&first, "delivery: notified");

    // agy ended: nothing reaches agentapi, and the sender sees the message wait
    drop(c1);
    std::thread::sleep(Duration::from_millis(500));
    let waiting = d.send("while closed");
    d.wait_sent(&waiting, "waiting (recipient offline)");

    // resumed: the same conversation, another address and token. Nothing is tried at the old
    // address; the hook has the agent say the new one, and what waited arrives at once.
    let c1 = Conversation::open(&d, "c-1", "tok-second");
    std::thread::sleep(Duration::from_secs(1));
    d.wait_sent(&waiting, "waiting (recipient offline)");
    assert_eq!(d.failed_attempts(), []);
    let asked = c1.hook();
    assert!(asked.contains("`conde whoami`"), "{asked}");
    assert_eq!(c1.hook(), "{}\n", "asked once, not at every model call");
    c1.ok(&["whoami"]);
    d.wait_delivered("c-1 tok-second ", &waiting);
    assert_eq!(d.failed_attempts(), []);

    // /clear: the name moves to the new conversation, and the old one gets nothing more
    drop(c1);
    let c2 = Conversation::open(&d, "c-2", "tok-second");
    c2.ok(&["register", "google-helper"]);
    let last = d.send("after clear");
    d.wait_delivered("c-2 tok-second ", &last);

    // the tokens are in the route files only
    for text in [d.log(), doctor] {
        assert!(!text.contains("tok-"), "{text}");
    }
    for file in ["conde.db", "conde.db-wal"] {
        let bytes = std::fs::read(d.root.join("data").join(file)).unwrap_or_default();
        assert!(!bytes.windows(4).any(|w| w == b"tok-"), "{file}");
    }
}

/// agy's sandbox hides the socket: the error says what to do, and no route is recorded.
#[cfg(unix)]
#[test]
fn conde_in_the_antigravity_sandbox_says_to_leave_it() {
    let d = Daemon::start();
    let hidden = d.root.join("hidden.sock");
    let shell = [
        ("ANTIGRAVITY_CONVERSATION_ID", "c-box"),
        ("ANTIGRAVITY_ROOT_CONVERSATION_ID", "c-box"),
        ("ANTIGRAVITY_LS_ADDRESS", "localhost:1"),
        ("ANTIGRAVITY_CSRF_TOKEN", "tok-box"),
        ("CONDE_SOCK", hidden.to_str().unwrap()),
    ];
    let out = d.conde(Some("agy"), &shell, &["whoami"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("BypassSandbox set to true") && err.contains("cannot reach the conde daemon"),
        "{err}"
    );
    assert!(!d.root.join("data/antigravity").exists());
}

#[cfg(unix)]
#[test]
fn an_antigravity_conversation_registered_over_mcp_is_asked_for_its_route() {
    let d = Daemon::start();
    d.ok(Some("codex"), ALICE, &["register", "alice"]);
    let c = Conversation::open(&d, "c-mcp", "tok-mcp");
    let reply = c.spawned(
        "mcp",
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "register",
            "arguments": {"name": "google-helper"},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
                "antigravity.google/conversation_id": "c-mcp",
                "antigravity.google/root_conversation_id": "c-mcp",
            },
        }}),
    );
    assert!(reply.contains("(antigravity:c-mcp@testhost)"), "{reply}");
    let id = d.send("before the route is known");
    assert!(c.hook().contains("`conde whoami`"));
    c.ok(&["whoami"]);
    d.wait_delivered("c-mcp tok-mcp ", &id);
}
