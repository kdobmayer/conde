//! `conde setup` on temp homes, Linux, macOS and Windows branches, with a fake host
//! standing in for systemctl, launchctl, schtasks, the claude CLI and the terminal.
//! Never touches the real ~/.claude, ~/.codex or ~/.config.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use conde::protocol::v2::BoardInfo;
use conde::setup::{self, CmdOut, Env, Host, Options, Os, Publish, WindowsEnv};
use conde::{paths, util};

/// The query whose `Last Result` column says whether the task runs.
const QUERY_CSV: &str = "schtasks /Query /TN conde /FO CSV /V /NH";

struct Fake {
    on_path: HashSet<&'static str>,
    calls: Vec<String>,
    launchd_loaded: bool,
    claude_json: PathBuf,
    fail: Option<&'static str>,
    alive: bool,
    /// The bridge a `schtasks /Run` starts exits at once (its last result 1).
    run_exits: bool,
    /// How many pipe checks after End still find the stopped bridge holding the pipe.
    lingers: u32,
    /// A `schtasks /Run` came while the pipe was still held.
    run_while_held: bool,
    /// The task's last result while it does not run: 267014 after End, 1 after a Run that exited.
    ended: i64,
    print_out: String,
    show_out: String,
    /// What the human types at each prompt; empty: there is no terminal.
    answers: VecDeque<String>,
    prompts: Vec<String>,
    /// The daemon's answer per op; an op without one is refused.
    daemon: HashMap<&'static str, Result<Value, String>>,
    daemon_calls: Vec<(String, Option<String>, Value)>,
    /// board.info over HTTPS (the v1 credential move).
    info: Option<Result<BoardInfo, String>>,
    /// What `loginctl show-user <uid> --property=Linger --value` prints; None: the call fails.
    linger: Option<&'static str>,
    /// The task's last result while the bridge runs: 267009 (0x41301), or what Task Scheduler
    /// writes over it when it refuses a launch because an instance runs.
    running_result: i64,
    /// What a `conde.exe --version` probe prints; None: the default empty answer.
    exe_version: Option<&'static str>,
}

impl Fake {
    fn new(env: &Env, on_path: &[&'static str]) -> Fake {
        Fake {
            on_path: on_path.iter().copied().collect(),
            calls: Vec::new(),
            launchd_loaded: false,
            claude_json: env.claude_json(),
            fail: None,
            alive: false,
            run_exits: false,
            lingers: 0,
            run_while_held: false,
            ended: 267011,
            print_out: String::new(),
            show_out: String::new(),
            answers: VecDeque::new(),
            prompts: Vec::new(),
            daemon: HashMap::new(),
            daemon_calls: Vec::new(),
            info: None,
            linger: Some("no"),
            running_result: 267009,
            exe_version: None,
        }
    }

    fn take_calls(&mut self) -> Vec<String> {
        std::mem::take(&mut self.calls)
    }
}

impl Host for Fake {
    fn which(&self, prog: &str) -> Option<PathBuf> {
        self.on_path
            .contains(prog)
            .then(|| PathBuf::from(format!("/fake/bin/{prog}")))
    }

    fn run(&mut self, prog: &str, args: &[&str]) -> anyhow::Result<CmdOut> {
        let name = Path::new(prog)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let line = format!("{name} {}", args.join(" "));
        self.calls.push(line.clone());
        let mut ok = self.fail.is_none_or(|f| !line.starts_with(f));
        let mut stdout = String::new();
        match (name.as_str(), args) {
            ("claude", ["mcp", "add", "--scope", "user", server, rest @ ..]) => {
                // what the real CLI (2.1.296) does: a user-scope stdio entry in ~/.claude.json,
                // its -e KEY=VALUE pairs as env
                let dash = rest
                    .iter()
                    .position(|a| *a == "--")
                    .expect("-- before the command");
                let mut env = serde_json::Map::new();
                for pair in rest[..dash].chunks(2) {
                    assert_eq!(pair[0], "-e", "{line}");
                    let (k, v) = pair[1].split_once('=').unwrap();
                    env.insert(k.into(), v.into());
                }
                let (cmd, args) = (rest[dash + 1], &rest[dash + 2..]);
                let text = std::fs::read_to_string(&self.claude_json).unwrap_or_default();
                let entry = json!({"type": "stdio", "command": cmd, "args": args, "env": env});
                std::fs::write(
                    &self.claude_json,
                    setup::json_set(&text, &["mcpServers", server], &entry)?,
                )?;
            }
            ("claude", ["mcp", "remove", "--scope", "user", server]) => {
                let mut v: Value =
                    serde_json::from_str(&std::fs::read_to_string(&self.claude_json)?)?;
                v["mcpServers"].as_object_mut().unwrap().remove(*server);
                std::fs::write(&self.claude_json, v.to_string())?;
            }
            ("launchctl", ["print", _]) => {
                ok = self.launchd_loaded;
                stdout = self.print_out.clone();
            }
            ("systemctl", ["--user", "show", ..]) => stdout = self.show_out.clone(),
            ("loginctl", ["show-user", "501", "--property=Linger", "--value"]) => match self.linger
            {
                Some(v) => stdout = format!("{v}\n"),
                None => ok = false,
            },
            // the task: End stops the bridge, Run starts it; the CSV query's 7th column is the
            // last result, 0x41301 while it runs
            ("schtasks", ["/End", ..]) if ok => {
                self.alive = false;
                self.ended = 267014;
            }
            ("schtasks", ["/Run", ..]) if ok => {
                self.run_while_held |= self.lingers > 0;
                self.alive = !self.run_exits;
                self.ended = 1;
            }
            ("schtasks", ["/Query", _, _, "/FO", "CSV", "/V", "/NH"]) => {
                let last = if self.alive {
                    self.running_result
                } else {
                    self.ended
                };
                stdout = format!(
                    "\"HOST\",\"\\conde\",\"N/A\",\"Running\",\"Interactive only\",\"10/29/2026 9:00:00 AM\",\"{last}\",\"krisz\"\r\n"
                );
            }
            // the user PATH edit: it says when it changed the value
            ("powershell", ["-NoProfile", "-NonInteractive", "-EncodedCommand", _]) => {
                stdout = "changed\r\n".into()
            }
            ("conde.exe", ["--version"]) if self.exe_version.is_some() => {
                stdout = format!("{}\n", self.exe_version.unwrap())
            }
            ("launchctl", ["bootstrap", ..]) => self.launchd_loaded = true,
            ("launchctl", ["bootout", _]) => self.launchd_loaded = false,
            _ => {}
        }
        Ok(CmdOut {
            ok,
            stdout,
            stderr: if ok { String::new() } else { "boom".into() },
        })
    }

    fn held(&mut self, _socket: &Path) -> bool {
        if self.lingers > 0 {
            self.lingers -= 1;
            return true;
        }
        self.alive
    }

    fn reach(&mut self, _socket: &Path) -> Result<(), String> {
        if self.alive {
            Ok(())
        } else {
            Err("No such file or directory (os error 2)".into())
        }
    }

    fn terminal(&self) -> bool {
        !self.answers.is_empty()
    }

    fn ask(&mut self, prompt: &str) -> Option<String> {
        let answer = self.answers.pop_front()?;
        self.prompts.push(prompt.to_string());
        Some(answer)
    }

    fn daemon(
        &mut self,
        _socket: &Path,
        op: &str,
        board: Option<&str>,
        body: Value,
    ) -> Result<Value, String> {
        self.daemon_calls
            .push((op.to_string(), board.map(Into::into), body));
        self.daemon
            .get(op)
            .cloned()
            .unwrap_or_else(|| Err(format!("unknown op {op}")))
    }

    fn board_info(&mut self, _server: &str, _key: &str) -> anyhow::Result<BoardInfo> {
        match self.info.clone() {
            Some(Ok(i)) => Ok(i),
            Some(Err(e)) => Err(anyhow::anyhow!(e)),
            None => Err(anyhow::anyhow!("no board here")),
        }
    }
}

fn temp_root() -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("setup-{}", util::new_ulid()));
    std::fs::create_dir_all(root.join("home")).unwrap();
    root
}

fn env(root: &Path, os: Os) -> Env {
    Env {
        os,
        home: root.join("home"),
        uid: 501,
        xdg_config_home: None,
        claude_config_dir: None,
        codex_home: None,
        xdg_data_home: None,
        conde_data: None,
        exe: root.join("bin/conde"),
        path: "/usr/local/bin:/usr/bin:/bin".into(),
        socket: root.join("run/conde.sock"),
        default_socket: root.join("run/conde.sock"),
        windows: None,
    }
}

/// The `claude mcp add` setup runs for MCP server `name`.
fn add_call(env: &Env, name: &str) -> String {
    format!(
        "claude mcp add --scope user {name} -e CONDE_SOCK={} -- {} mcp",
        env.socket.display(),
        env.exe.display()
    )
}

/// The Codex entry setup writes for MCP server `name`.
#[cfg(unix)]
fn codex_entry(env: &Env, name: &str) -> String {
    format!(
        "[mcp_servers.{name}]\ncommand = \"{}\"\nargs = [\"mcp\"]\nenv = {{ CONDE_SOCK = \"{}\" }}\n",
        env.exe.display(),
        env.socket.display()
    )
}

fn run(env: &Env, opts: &Options, host: &mut Fake) -> (bool, String) {
    let mut out = Vec::new();
    let ok = setup::run(env, opts, host, &mut out).unwrap();
    (ok, String::from_utf8(out).unwrap())
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Every file setup wrote, relative to the temp root.
fn files(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, acc: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, root, acc);
            } else {
                acc.push(p.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut acc = Vec::new();
    walk(root, root, &mut acc);
    acc.sort();
    acc
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn linux_full_setup_then_idempotent_rerun() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let opts = Options::select(false, false, false, false, false);
    let mut host = Fake::new(&env, &["systemctl", "claude", "codex"]);
    let exe = env.exe.display().to_string();

    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert_eq!(
        host.take_calls(),
        [
            "systemctl --user daemon-reload".to_string(),
            "systemctl --user enable conde.service".into(),
            "systemctl --user start conde.service".into(),
            add_call(&env, "conde"),
        ]
    );
    assert!(
        out.contains("service: wrote ~/.config/systemd/user/conde.service"),
        "{out}"
    );
    assert!(
        out.contains("claude: set crossSessionInbound to \"accept\" in ~/.claude/settings.json"),
        "{out}"
    );
    assert!(
        out.contains("codex: added MCP server conde to ~/.codex/config.toml"),
        "{out}"
    );
    // no workspace enrolled: the default guide, and no one named to write to
    assert!(
        out.ends_with("\n\nSetup guide: https://conde.cloud/docs/setup\n"),
        "{out}"
    );
    assert!(
        !out.contains("Questions:") && !out.contains("kdobmayer/desk"),
        "{out}"
    );

    let unit = read(&env.systemd_unit());
    assert!(
        unit.contains(&format!("ExecStart={exe} daemon\n")),
        "{unit}"
    );
    assert!(
        unit.contains("\nEnvironment=\"PATH=/usr/local/bin:/usr/bin:/bin\"\n"),
        "{unit}"
    );
    // the service resolves the same socket as the CLI that ran setup (as the launchd agent does)
    assert!(
        unit.contains(&format!(
            "\nEnvironment=\"CONDE_SOCK={}\"\n",
            env.socket.display()
        )),
        "{unit}"
    );
    assert!(unit.contains("Restart=always"), "{unit}");
    assert_eq!(
        read(&env.claude_skill()),
        setup::skill_text(setup::CLAUDE_SKILL, "conde", None, &[])
    );
    assert_eq!(
        read(&env.codex_skill()),
        setup::skill_text(setup::CODEX_SKILL, "conde", None, &[])
    );
    assert!(
        setup::CLAUDE_SKILL.starts_with("---\nname: conde\n")
            && setup::CODEX_SKILL.contains("Codex")
    );
    let claude_json: Value = serde_json::from_str(&read(&env.claude_json())).unwrap();
    assert_eq!(claude_json["mcpServers"]["conde"]["command"], exe);
    let settings: Value = serde_json::from_str(&read(&env.claude_settings())).unwrap();
    assert_eq!(settings["crossSessionInbound"], "accept");
    assert!(read(&env.codex_config()).contains(&codex_entry(&env, "conde")));
    let written = files(&root);
    assert_eq!(
        written,
        [
            "home/.claude.json",
            "home/.claude/settings.json",
            "home/.claude/skills/conde/SKILL.md",
            "home/.codex/config.toml",
            "home/.codex/skills/conde/SKILL.md",
            "home/.config/systemd/user/conde.service",
        ]
    );

    // second run: nothing rewritten, nothing re-registered, nobody asked
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert_eq!(
        host.take_calls(),
        [
            "systemctl --user enable conde.service",
            "systemctl --user start conde.service"
        ]
    );
    for line in [
        "service: unchanged ~/.config/systemd/user/conde.service",
        "claude: skill unchanged ~/.claude/skills/conde/SKILL.md",
        "claude: MCP server conde unchanged (user scope)",
        "claude: crossSessionInbound already \"accept\" in ~/.claude/settings.json",
        "codex: skill unchanged ~/.codex/skills/conde/SKILL.md",
        "codex: MCP server conde unchanged in ~/.codex/config.toml",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert_eq!(files(&root), written);

    // the binary moved: the unit restarts, the MCP entry is replaced
    let moved = Env {
        exe: root.join("bin2/conde"),
        ..env.clone()
    };
    let (ok, out) = run(&moved, &opts, &mut host);
    assert!(ok, "{out}");
    let calls = host.take_calls();
    assert!(
        calls.contains(&"systemctl --user restart conde.service".to_string()),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"claude mcp remove --scope user conde".to_string()),
        "{calls:?}"
    );
    assert!(
        read(&env.codex_config())
            .matches("[mcp_servers.conde]")
            .count()
            == 1
    );
    assert!(read(&env.codex_config()).contains("bin2/conde"));
    let _ = std::fs::remove_dir_all(&root);
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn macos_launch_agent_runs_the_single_daemon() {
    let root = temp_root();
    let env = env(&root, Os::MacOs);
    let opts = Options::select(false, false, false, true, false);
    let mut host = Fake::new(&env, &[]);
    let plist_path = env.launchd_plist();
    assert!(plist_path.ends_with("home/Library/LaunchAgents/space.nativeai.conde.plist"));

    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    let target = "gui/501/space.nativeai.conde";
    let bootstrap = format!("launchctl bootstrap gui/501 {}", plist_path.display());
    assert_eq!(
        host.take_calls(),
        [format!("launchctl print {target}"), bootstrap.clone()]
    );
    let plist = read(&plist_path);
    for needle in [
        "<key>Label</key>\n  <string>space.nativeai.conde</string>",
        &format!(
            "<string>{}</string>\n    <string>daemon</string>\n  </array>",
            env.exe.display()
        ),
        "<key>RunAtLoad</key>\n  <true/>",
        "<key>KeepAlive</key>\n  <true/>",
        &format!(
            "<key>CONDE_SOCK</key>\n    <string>{}</string>",
            env.socket.display()
        ),
        &format!(
            "<string>{}</string>",
            root.join("home/Library/Logs/conde/conde.log").display()
        ),
    ] {
        assert!(plist.contains(needle), "missing {needle:?} in\n{plist}");
    }
    assert!(root.join("home/Library/Logs/conde").is_dir());
    assert!(
        out.contains("service: loaded space.nativeai.conde"),
        "{out}"
    );
    assert!(
        !files(&root).iter().any(|f| f.contains(".config")),
        "no systemd unit on macOS"
    );

    let (ok, _) = run(&env, &opts, &mut host);
    assert!(ok);
    assert_eq!(
        host.take_calls(),
        [
            format!("launchctl print {target}"),
            format!("launchctl kickstart {target}")
        ]
    );

    // a v1 agent that named a server is rewritten to the single daemon and reloaded
    std::fs::write(&plist_path, plist.replace("<string>daemon</string>", "<string>daemon</string>\n    <string>--server</string>\n    <string>wss://conde.nativeai.space</string>")).unwrap();
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert_eq!(
        host.take_calls(),
        [
            format!("launchctl print {target}"),
            format!("launchctl bootout {target}"),
            bootstrap
        ]
    );
    assert!(!read(&plist_path).contains("--server"));
    let _ = std::fs::remove_dir_all(&root);
}

fn windows_env(root: &Path) -> Env {
    let pipe = PathBuf::from(r"\\.\pipe\conde-krisz");
    Env {
        windows: Some(WindowsEnv {
            appdata: root.join("home/AppData/Roaming"),
            local_appdata: root.join("home/AppData/Local"),
            install_dir: None,
            user_sid: "S-1-5-21-1004336348-1177238915-682003330-1001".into(),
        }),
        path: r"C:\Windows\system32;C:\Users\krisz\AppData\Local\conde\bin".into(),
        socket: pipe.clone(),
        default_socket: pipe,
        ..env(root, Os::Windows)
    }
}

fn utf16(raw: &[u8]) -> String {
    assert_eq!(&raw[..2], &[0xFF, 0xFE], "a byte order mark");
    let units: Vec<u16> = raw[2..]
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).unwrap()
}

#[test]
fn windows_scheduled_task_runs_the_single_daemon_and_configs_land_at_windows_paths() {
    let root = temp_root();
    let env = windows_env(&root);
    let opts = Options::select(true, true, false, true, false);
    let mut host = Fake::new(&env, &["claude", "codex"]);
    let task = env.windows_task();
    // under %USERPROFILE%\.conde, out of AppData, which a packaged app's shells see redirected
    assert_eq!(task, root.join("home/.conde/conde-task.xml"));
    assert_eq!(env.boards_dir(), root.join("home/.conde/config/boards"));
    assert_eq!(env.windows_log(), root.join("home/.conde/data/conde.log"));
    // while a file is left at the old place from AppData, it stays in use, never a fresh new one
    let old_config = root.join("home/AppData/Roaming/conde");
    std::fs::create_dir_all(&old_config).unwrap();
    std::fs::write(old_config.join("default-board"), "local\n").unwrap();
    assert_eq!(env.boards_dir(), old_config.join("boards"));
    std::fs::remove_dir_all(&old_config).unwrap();

    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    let create = format!("schtasks /Create /TN conde /XML {} /F", task.display());
    let calls = host.take_calls();
    assert_eq!(
        calls[..5],
        [
            "schtasks /Query /TN conde".to_string(),
            create.clone(),
            QUERY_CSV.into(),
            "schtasks /Run /TN conde".into(),
            QUERY_CSV.into()
        ]
    );
    assert!(calls.contains(&add_call(&env, "conde")), "{calls:?}");
    assert!(add_call(&env, "conde").contains(r"-e CONDE_SOCK=\\.\pipe\conde-krisz"));
    let xml = utf16(&std::fs::read(&task).unwrap());
    for needle in [
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<Task version=\"1.2\"",
        "<LogonTrigger>\r\n      <Enabled>true</Enabled>\r\n      <UserId>S-1-5-21-1004336348-1177238915-682003330-1001</UserId>",
        "<Principal id=\"Author\">\r\n      <UserId>S-1-5-21-1004336348-1177238915-682003330-1001</UserId>",
        "<LogonType>InteractiveToken</LogonType>",
        "<RunLevel>LeastPrivilege</RunLevel>",
        "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
        "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
        "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
        "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
        &format!(
            "<Command>{}</Command>\r\n      <Arguments>daemon</Arguments>",
            env.exe.display()
        ),
    ] {
        assert!(xml.contains(needle), "missing {needle:?} in\n{xml}");
    }
    assert!(!xml.replace("\r\n", "").contains('\n'), "CRLF only");
    assert!(out.contains("service: started conde"), "{out}");
    assert!(out.contains("conde.log"), "{out}");
    assert!(
        !out.contains("logon environment"),
        "nothing relocated: {out}"
    );
    // the Claude and Codex configs at their Windows homes (%USERPROFILE%\.claude.json, .codex)
    let claude = serde_json::from_str::<Value>(&read(&env.claude_json())).unwrap();
    assert_eq!(
        claude["mcpServers"]["conde"]["env"]["CONDE_SOCK"],
        r"\\.\pipe\conde-krisz"
    );
    assert_eq!(env.codex_config(), root.join("home/.codex/config.toml"));
    let (exe, sock) = (
        env.exe.display().to_string(),
        env.socket.display().to_string(),
    );
    assert_eq!(
        setup::codex_config_edit(&read(&env.codex_config()), "conde", &exe, &sock).unwrap(),
        None,
        "entry in place"
    );
    assert!(
        read(&env.codex_config()).contains(r"CONDE_SOCK = '\\.\pipe\conde-krisz'"),
        "{}",
        read(&env.codex_config())
    );
    assert!(
        !files(&root)
            .iter()
            .any(|f| f.contains(".config") || f.contains("Library")),
        "{:?}",
        files(&root)
    );

    // a running bridge (one that knows boards) with the same task: nothing to do
    host.alive = true;
    host.daemon
        .insert("board.list", Ok(json!({"boards": [{"board": "local"}]})));
    let (ok, out) = run(
        &env,
        &Options::select(false, false, false, true, false),
        &mut host,
    );
    assert!(ok, "{out}");
    assert_eq!(host.take_calls(), ["schtasks /Query /TN conde"]);
    assert!(out.contains("service: conde already running"), "{out}");
    let (ok, check) = verify(
        &env,
        &Options::select(false, false, false, true, false),
        &mut host,
    );
    assert!(ok, "{check}");
    assert!(
        check.contains("service: %USERPROFILE%\\.conde") && check.contains("up to date"),
        "{check}"
    );

    // a moved binary rewrites the task and restarts the running bridge
    let moved = Env {
        exe: root.join("bin2/conde.exe"),
        ..env.clone()
    };
    let (ok, out) = run(
        &moved,
        &Options::select(false, false, false, true, false),
        &mut host,
    );
    assert!(ok, "{out}");
    assert_eq!(
        host.take_calls(),
        [
            "schtasks /Query /TN conde".to_string(),
            create,
            "schtasks /End /TN conde".into(),
            QUERY_CSV.into(),
            "schtasks /Run /TN conde".into(),
            QUERY_CSV.into()
        ]
    );
    assert!(out.contains("service: restarted conde"), "{out}");

    // a restart that did not happen is reported, not claimed
    let moved_back = Env {
        exe: root.join("bin3/conde.exe"),
        ..env.clone()
    };
    host.fail = Some("schtasks /End");
    let (ok, out) = run(
        &moved_back,
        &Options::select(false, false, false, true, false),
        &mut host,
    );
    assert!(!ok, "{out}");
    assert!(
        out.contains(
            "service: FAILED: restart of conde incomplete: `schtasks /End /TN conde` failed: boom"
        ),
        "{out}"
    );
    assert!(!out.contains("service: restarted"), "{out}");
    host.fail = None;
    host.take_calls();

    // a directory relocated only in this shell does not reach the task: said so
    let relocated = Env {
        claude_config_dir: Some(root.join("cc")),
        ..env.clone()
    };
    let (_, out) = run(
        &relocated,
        &Options::select(false, false, false, true, false),
        &mut host,
    );
    assert!(
        out.contains("set CLAUDE_CONFIG_DIR persistently (setx NAME value)"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The PowerShell script an `-EncodedCommand` call carries.
fn decoded(call: &str) -> String {
    use base64::Engine as _;
    let b64 = call.rsplit(' ').next().unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap();
    let units: Vec<u16> = bytes
        .chunks(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).unwrap()
}

/// 0.5.17 and earlier installed conde.exe in %LOCALAPPDATA%\conde\bin and named it in the task
/// and the MCP entries. Run from there, conde copies itself to %USERPROFILE%\.conde\bin, swaps
/// the user PATH entry, and the task, the Claude entry and the Codex entry name the new binary
/// under their own names (the old binary counts as this one, not as another instance).
// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn windows_binary_moves_out_of_appdata_and_the_task_and_mcp_entries_follow() {
    let root = temp_root();
    let legacy_dir = root.join("home/AppData/Local/conde/bin");
    let legacy = legacy_dir.join("conde.exe");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(&legacy, b"this build").unwrap();
    let old = Env {
        exe: legacy.clone(),
        path: format!(r"C:\Windows\system32;{}", legacy_dir.display()),
        ..windows_env(&root)
    };
    enrolled(&old);
    // what 0.5.17's setup left: the task (moved to .conde by the first run) and both MCP entries
    let task = old.windows_task();
    std::fs::create_dir_all(task.parent().unwrap()).unwrap();
    std::fs::write(&task, setup::utf16_file(&setup::task_xml(&old))).unwrap();
    let sock = old.socket.display().to_string();
    claude_servers(
        &old,
        json!({"conde": {"type": "stdio", "command": legacy.display().to_string(), "args": ["mcp"], "env": {"CONDE_SOCK": sock}}}),
    );
    std::fs::create_dir_all(old.codex_config().parent().unwrap()).unwrap();
    std::fs::write(
        old.codex_config(),
        format!(
            "[mcp_servers.conde]\ncommand = '{}'\nargs = [\"mcp\"]\nenv = {{ CONDE_SOCK = '{sock}' }}\n",
            legacy.display()
        ),
    )
    .unwrap();
    let new_exe = root.join("home/.conde/bin/conde.exe");
    assert_eq!(old.moved_exe(), Some(new_exe.clone()));
    let mut host = Fake::new(&old, &["claude", "codex"]);
    host.alive = true;
    host.daemon
        .insert("board.list", Ok(json!({"boards": [{"board": "local"}]})));

    // setup --check names the old place
    let (ok, check) = verify(
        &old,
        &Options::select(false, false, false, true, false),
        &mut host,
    );
    assert!(!ok, "{check}");
    assert!(
        check.contains(r"ISSUE   binary: %USERPROFILE%\AppData/Local/conde/bin/conde.exe is where conde was up to 0.5.17; it belongs in %USERPROFILE%\.conde/bin/conde.exe; run: conde setup"),
        "{check}"
    );
    host.take_calls();

    let mut out = Vec::new();
    let env = setup::adopt_home_bin(&old, &mut host, &mut out)
        .unwrap()
        .expect("the binary moves");
    let said = String::from_utf8(out).unwrap();
    assert_eq!(env.exe, new_exe);
    assert_eq!(std::fs::read(&new_exe).unwrap(), b"this build");
    assert!(
        legacy.exists(),
        "the old copy stays for shells started before"
    );
    assert_eq!(
        env.path,
        format!(
            r"C:\Windows\system32;{}",
            new_exe.parent().unwrap().display()
        )
    );
    assert!(said.contains("conde: copied "), "{said}");
    assert!(said.contains("your user PATH has "), "{said}");
    let calls = host.take_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].starts_with("powershell -NoProfile -NonInteractive -EncodedCommand "));
    let script = decoded(&calls[0]);
    assert!(
        script.contains(&format!(
            "$old = '{}'; $new = '{}'",
            legacy_dir.display(),
            new_exe.parent().unwrap().display()
        )),
        "{script}"
    );
    assert!(script.contains("DoNotExpandEnvironmentNames"), "{script}");
    assert_eq!(env.moved_exe(), None, "moved once");

    // conde update's half: the task names the new binary and the bridge restarts onto it; the
    // Claude and Codex entries keep the name conde and run the new binary
    let mut out = Vec::new();
    assert!(setup::set_up_moved(&env, &mut host, &mut out, true).unwrap());
    let said = String::from_utf8(out).unwrap();
    let calls = host.take_calls();
    let create = format!("schtasks /Create /TN conde /XML {} /F", task.display());
    for want in [
        "claude mcp remove --scope user conde".to_string(),
        add_call(&env, "conde"),
        create.clone(),
        "schtasks /End /TN conde".into(),
        "schtasks /Run /TN conde".into(),
    ] {
        assert!(calls.contains(&want), "{want} not in {calls:?}");
    }
    assert!(!said.contains("another conde instance"), "{said}");
    assert!(said.contains("service: restarted conde"), "{said}");
    let xml = utf16(&std::fs::read(&task).unwrap());
    assert!(
        xml.contains(&format!("<Command>{}</Command>", new_exe.display())),
        "{xml}"
    );
    let claude = serde_json::from_str::<Value>(&read(&env.claude_json())).unwrap();
    assert_eq!(
        claude["mcpServers"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["conde"]
    );
    assert_eq!(
        claude["mcpServers"]["conde"]["command"],
        new_exe.display().to_string()
    );
    let codex = read(&env.codex_config());
    assert!(
        codex.contains(&new_exe.display().to_string()) && !codex.contains("AppData"),
        "{codex}"
    );
    assert!(!codex.contains("[mcp_servers.conde-"), "{codex}");

    // the task already names the new binary (the bridge moved it): conde update still restarts
    // the bridge onto it, though the bridge knows every board and runs the build of the old
    // binary that runs the update (the one it replaced at the new place)
    host.daemon.insert(
        "board.list",
        Ok(json!({"boards": [{"board": "local"}, {"board": "dakai"}]})),
    );
    host.daemon
        .insert("doctor", Ok(json!({"build": conde::VERSION})));
    let mut out = Vec::new();
    assert!(setup::set_up_moved(&env, &mut host, &mut out, true).unwrap());
    let said = String::from_utf8(out).unwrap();
    let calls = host.take_calls();
    assert!(!calls.contains(&create), "unchanged: {calls:?}");
    for want in ["schtasks /End /TN conde", "schtasks /Run /TN conde"] {
        assert!(calls.iter().any(|c| c == want), "{want} not in {calls:?}");
    }
    assert!(said.contains("service: restarted conde"), "{said}");

    // the bridge's half (it runs as the task): the task is only re-registered, never ended
    std::fs::write(&task, setup::utf16_file(&setup::task_xml(&old))).unwrap();
    let mut out = Vec::new();
    assert!(setup::set_up_moved(&env, &mut host, &mut out, false).unwrap());
    let calls = host.take_calls();
    assert_eq!(calls.last(), Some(&create), "{calls:?}");
    assert!(
        !calls
            .iter()
            .any(|c| c.contains("/End") || c.contains("/Run")),
        "{calls:?}"
    );

    // an old terminal still runs an older build from the old place: the newer one at the new
    // place stays (never a downgrade), and setup names it; an older one there is replaced
    std::fs::write(&legacy, b"an older build").unwrap();
    host.exe_version = Some("conde 99.0.0 (abc 2026-11-04)");
    let mut out = Vec::new();
    let kept = setup::adopt_home_bin(&old, &mut host, &mut out)
        .unwrap()
        .unwrap();
    assert_eq!(kept.exe, new_exe);
    assert_eq!(std::fs::read(&new_exe).unwrap(), b"this build");
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("is this build or newer; it stays")
    );
    host.exe_version = Some("conde 0.0.1 (abc 2026-01-01)");
    let mut out = Vec::new();
    setup::adopt_home_bin(&old, &mut host, &mut out).unwrap();
    assert_eq!(std::fs::read(&new_exe).unwrap(), b"an older build");
    host.exe_version = None;
    host.take_calls();

    // the bridge running from the new place sets the user PATH right while the PATH it got still
    // names the old directory (an edit from a packaged shell never left that app's registry copy)
    let new_dir = new_exe.parent().unwrap().display().to_string();
    for (path, edits) in [
        (format!(r"C:\Windows;{}", legacy_dir.display()), true),
        (r"C:\Windows".to_string(), true),
        (format!(r"C:\Windows;{new_dir}"), false),
    ] {
        let at_home = Env {
            path: path.clone(),
            ..env.clone()
        };
        let mut out = Vec::new();
        setup::repair_user_path(&at_home, &mut host, &mut out).unwrap();
        let calls = host.take_calls();
        assert_eq!(calls.len(), usize::from(edits), "{path}: {calls:?}");
        if edits {
            assert!(decoded(&calls[0]).contains(&format!("$new = '{new_dir}'")));
        }
    }

    // $CONDE_INSTALL_DIR places the binary itself: nothing moves
    let mut placed = old.clone();
    placed.windows.as_mut().unwrap().install_dir = Some(legacy_dir.clone());
    assert_eq!(placed.moved_exe(), None);
    let mut out = Vec::new();
    assert!(
        setup::adopt_home_bin(&placed, &mut host, &mut out)
            .unwrap()
            .is_none()
    );
    setup::repair_user_path(&placed, &mut host, &mut out).unwrap();
    assert!(host.take_calls().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// The copy to the new place takes conde update's lock on that binary: while an update holds it,
/// the copy waits, so the version it probed is the one it decides on.
// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn the_binary_copy_waits_for_an_update_of_the_new_place() {
    let root = temp_root();
    let legacy_dir = root.join("home/AppData/Local/conde/bin");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(legacy_dir.join("conde.exe"), b"this build").unwrap();
    let old = Env {
        exe: legacy_dir.join("conde.exe"),
        ..windows_env(&root)
    };
    let new_exe = old.moved_exe().unwrap();
    std::fs::create_dir_all(new_exe.parent().unwrap()).unwrap();
    let held = conde::update::Lock::acquire(&new_exe).unwrap();
    let mut host = Fake::new(&old, &[]);
    let copy = std::thread::spawn(move || {
        let mut out = Vec::new();
        setup::adopt_home_bin(&old, &mut host, &mut out)
            .unwrap()
            .unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!new_exe.exists(), "copied while an update held the lock");
    assert!(!copy.is_finished());
    drop(held);
    assert_eq!(copy.join().unwrap().exe, new_exe);
    assert_eq!(std::fs::read(&new_exe).unwrap(), b"this build");
    let _ = std::fs::remove_dir_all(&root);
}

/// The task's one-minute trigger, or a Run, that comes while an instance runs is refused
/// (IgnoreNew), and Task Scheduler writes 0x800710E0 over the last result of the running task:
/// that is a running bridge, not one that exited.
// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn a_launch_refused_while_the_bridge_runs_is_not_an_exit() {
    // schtasks prints the result signed, PowerShell unsigned
    for refused in [-2147020576_i64, 2147946720] {
        let root = temp_root();
        let env = windows_env(&root);
        let mut host = Fake::new(&env, &[]);
        host.running_result = refused;
        let (ok, out) = run(
            &env,
            &Options::select(false, false, false, true, false),
            &mut host,
        );
        assert!(ok, "{out}");
        assert!(out.contains("service: started conde"), "{out}");
        assert!(!out.contains("exited"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn receiver_policy_unset_becomes_accept_explicit_values_stay() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let settings = env.claude_settings();
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let mut opts = Options::select(true, false, false, false, false);
    let mut host = Fake::new(&env, &["claude"]);

    // unset (other keys present): set to accept, nothing asked, key order kept
    let original = "{\n  \"theme\": \"dark\",\n  \"a\": [1]\n}\n";
    std::fs::write(&settings, original).unwrap();
    opts.keep_receiver_policy = true;
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert!(out.contains("claude: crossSessionInbound left unset in ~/.claude/settings.json (--keep-receiver-policy)"), "{out}");
    assert_eq!(read(&settings), original);
    opts.keep_receiver_policy = false;
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert!(out.contains(
        "claude: set crossSessionInbound to \"accept\" in ~/.claude/settings.json (bypass-mode sessions receive conde \
notifications without approval; --keep-receiver-policy leaves it)"
    ), "{out}");
    assert_eq!(
        read(&settings),
        "{\n  \"crossSessionInbound\": \"accept\",\n  \"theme\": \"dark\",\n  \"a\": [1]\n}\n"
    );
    let (_, out) = run(&env, &opts, &mut host);
    assert!(
        out.contains("claude: crossSessionInbound already \"accept\""),
        "{out}"
    );

    // an explicit hold or refuse is the human's: reported, never changed
    for value in ["hold", "refuse"] {
        let explicit = format!("{{\"crossSessionInbound\": \"{value}\"}}\n");
        std::fs::write(&settings, &explicit).unwrap();
        let (ok, out) = run(&env, &opts, &mut host);
        assert!(ok, "{out}");
        assert!(out.contains(&format!("claude: note: crossSessionInbound is \"{value}\" in ~/.claude/settings.json, an explicit setting, left as is")), "{out}");
        assert_eq!(read(&settings), explicit);
    }
    // no settings file at all: created with accept
    std::fs::remove_file(&settings).unwrap();
    let (ok, _) = run(&env, &opts, &mut host);
    assert!(ok);
    assert_eq!(
        read(&settings),
        "{\n  \"crossSessionInbound\": \"accept\"\n}\n"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn without_claude_cli_and_with_relocated_config_dirs() {
    let root = temp_root();
    let mut env = env(&root, Os::Linux);
    env.claude_config_dir = Some(root.join("claude-cfg"));
    env.codex_home = Some(root.join("codex-home"));
    env.xdg_config_home = Some(root.join("xdg"));
    std::fs::create_dir_all(root.join("claude-cfg")).unwrap();
    std::fs::write(
        root.join("claude-cfg/.claude.json"),
        "{\"numStartups\": 3, \"mcpServers\": {\"x\": {\"command\": \"y\"}}}",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("codex-home")).unwrap();
    let codex_cfg = "# keep me\nmodel = \"gpt\"\n[mcp_servers.docs]\nurl = \"https://d\"";
    std::fs::write(root.join("codex-home/config.toml"), codex_cfg).unwrap();
    let opts = Options::select(false, false, false, false, true);
    let mut host = Fake::new(&env, &[]);

    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert!(out.contains("service: systemctl not found"), "{out}");
    assert!(
        out.contains("claude CLI not found; wrote the user-scope MCP entry conde into"),
        "{out}"
    );
    assert!(host.calls.is_empty(), "{:?}", host.calls);
    let cj: Value = serde_json::from_str(&read(&root.join("claude-cfg/.claude.json"))).unwrap();
    assert_eq!(cj["numStartups"], 3);
    assert_eq!(cj["mcpServers"]["x"]["command"], "y");
    let sock = env.socket.display().to_string();
    assert_eq!(
        cj["mcpServers"]["conde"],
        json!({"type": "stdio", "command": env.exe.display().to_string(), "args": ["mcp"], "env": {"CONDE_SOCK": sock}})
    );
    let toml = read(&root.join("codex-home/config.toml"));
    assert!(toml.starts_with(codex_cfg), "{toml}");
    assert!(toml.ends_with(&codex_entry(&env, "conde")), "{toml}");
    let written = files(&root);
    for f in [
        "claude-cfg/settings.json",
        "claude-cfg/skills/conde/SKILL.md",
        "codex-home/skills/conde/SKILL.md",
        "xdg/systemd/user/conde.service",
    ] {
        assert!(written.contains(&f.to_string()), "{f} not in {written:?}");
    }
    assert!(
        !written.iter().any(|f| f.starts_with("home/")),
        "{written:?}"
    );

    let before = written;
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(
        ok && !out.contains("wrote") && !out.contains("updated"),
        "{out}"
    );
    assert_eq!(files(&root), before);
    let _ = std::fs::remove_dir_all(&root);
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn a_failing_part_is_reported_and_the_rest_still_runs() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let opts = Options::select(false, false, false, false, false);
    let mut host = Fake::new(&env, &["systemctl", "claude"]);
    host.fail = Some("systemctl --user enable");
    std::fs::create_dir_all(env.codex_config().parent().unwrap()).unwrap();
    std::fs::write(env.codex_config(), "[mcp_servers.a\ncommand = \"a\"\n").unwrap();

    let (ok, out) = run(&env, &opts, &mut host);
    assert!(!ok);
    assert!(
        out.contains("service: FAILED: `systemctl --user enable conde.service` failed: boom"),
        "{out}"
    );
    assert!(
        out.contains("codex: FAILED: ~/.codex/config.toml left as is: not valid TOML"),
        "{out}"
    );
    assert_eq!(
        read(&env.codex_config()),
        "[mcp_servers.a\ncommand = \"a\"\n",
        "invalid TOML is never rewritten"
    );
    assert!(env.claude_skill().exists() && env.codex_skill().exists());
    let _ = std::fs::remove_dir_all(&root);
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn existing_codex_entry_is_updated_in_place() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    std::fs::create_dir_all(env.codex_config().parent().unwrap()).unwrap();
    let mine = "# my servers\n[mcp_servers.conde]\ncommand = \"/elsewhere/conde\"\nargs = [\"mcp\"]\nstartup_timeout_sec = 20\n";
    std::fs::write(env.codex_config(), mine).unwrap();
    let mut host = Fake::new(&env, &[]);
    let (ok, out) = run(
        &env,
        &Options::select(false, true, false, false, false),
        &mut host,
    );
    assert!(ok, "{out}");
    assert!(
        out.contains("codex: updated MCP server conde in ~/.codex/config.toml"),
        "{out}"
    );
    let want = format!(
        "{}env = {{ CONDE_SOCK = \"{}\" }}\n",
        mine.replace("/elsewhere/conde", &env.exe.display().to_string()),
        env.socket.display()
    );
    assert_eq!(read(&env.codex_config()), want);
    let _ = std::fs::remove_dir_all(&root);
}

/// Another conde instance's binary on this machine, which its `conde` MCP entries run.
#[cfg(unix)]
fn other_instance(root: &Path) -> String {
    let other = root.join("other/bin/conde");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, "#!/bin/sh\n").unwrap();
    other.display().to_string()
}

fn claude_servers(env: &Env, servers: Value) {
    std::fs::write(
        env.claude_json(),
        json!({"numStartups": 3, "mcpServers": servers}).to_string(),
    )
    .unwrap();
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn another_instances_conde_entry_stays_and_this_one_registers_as_conde_board() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let opts = Options::select(true, true, false, false, false);
    let other = other_instance(&root);
    let theirs = json!({"type": "stdio", "command": other, "args": ["mcp"], "env": {}});
    claude_servers(&env, json!({"conde": theirs}));
    std::fs::create_dir_all(env.codex_config().parent().unwrap()).unwrap();
    let codex_theirs = format!("[mcp_servers.conde]\ncommand = \"{other}\"\nargs = [\"mcp\"]\n");
    std::fs::write(env.codex_config(), &codex_theirs).unwrap();
    enrolled(&env);
    // the other instance's skills
    for skill in [env.claude_skill(), env.codex_skill()] {
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, "---\nname: conde\n---\ntheirs\n").unwrap();
    }
    let mut host = Fake::new(&env, &["claude"]);
    let exe = env.exe.display().to_string();

    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert_eq!(
        host.take_calls(),
        [add_call(&env, "conde-dakai")],
        "theirs is never removed"
    );
    for want in [
        format!(
            "claude: MCP server conde belongs to another conde instance ({other}); this one registers as conde-dakai"
        ),
        format!(
            "codex: MCP server conde belongs to another conde instance ({other}); this one registers as conde-dakai"
        ),
        "codex: updated MCP server conde-dakai in ~/.codex/config.toml".into(),
    ] {
        assert!(out.contains(&want), "missing {want:?} in:\n{out}");
    }
    let cj: Value = serde_json::from_str(&read(&env.claude_json())).unwrap();
    assert_eq!(cj["mcpServers"]["conde"], theirs);
    assert_eq!(cj["mcpServers"]["conde-dakai"]["command"], exe);
    let toml = read(&env.codex_config());
    assert!(toml.starts_with(&codex_theirs), "{toml}");
    for skill in [env.claude_skill(), env.codex_skill()] {
        assert_eq!(
            read(&skill),
            "---\nname: conde\n---\ntheirs\n",
            "the other instance's skill stays"
        );
    }
    for skill in [
        env.claude_skill_for("conde-dakai"),
        env.codex_skill_for("conde-dakai"),
    ] {
        let text = read(&skill);
        assert!(
            text.starts_with("---\nname: conde-dakai\n"),
            "{}",
            skill.display()
        );
        assert!(
            text.contains("tools of the `conde-dakai` MCP server"),
            "{}",
            skill.display()
        );
        assert!(!text.contains("tools of the `conde` MCP server"));
    }
    assert!(
        out.contains("claude: skill wrote ~/.claude/skills/conde-dakai/SKILL.md"),
        "{out}"
    );
    assert_eq!(
        cj["mcpServers"]["conde-dakai"]["env"]["CONDE_SOCK"],
        env.socket.display().to_string()
    );
    assert!(toml.contains(&codex_entry(&env, "conde-dakai")), "{toml}");

    // a rerun finds its own entry under the second name and changes nothing
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert!(host.take_calls().is_empty());
    for want in [
        "claude: skill unchanged ~/.claude/skills/conde-dakai/SKILL.md",
        "claude: MCP server conde-dakai unchanged (user scope)",
        "codex: skill unchanged ~/.codex/skills/conde-dakai/SKILL.md",
        "codex: MCP server conde-dakai unchanged in ~/.codex/config.toml",
    ] {
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }
    host.on_path.insert("codex");
    let (ok, out) = verify(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!(
            "ok      claude: MCP server conde-dakai registered at user scope ({exe} mcp)"
        )),
        "{out}"
    );
    assert!(
        out.contains("ok      codex: skill ~/.codex/skills/conde-dakai/SKILL.md up to date"),
        "{out}"
    );
    assert!(
        out.contains("ok      claude: skill ~/.claude/skills/conde-dakai/SKILL.md up to date"),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "ok      codex: MCP server conde-dakai registered in ~/.codex/config.toml ({exe} mcp)"
        )),
        "{out}"
    );

    // enrolling another board later does not move the registration
    let cfg = conde::boards::BoardConfig {
        server: "https://b.test".into(),
        host_id: "box".into(),
        owner: "k".into(),
        key: "k".into(),
    };
    conde::boards::store(&env.boards_dir().join("acme.json"), "acme", &cfg).unwrap();
    std::fs::write(env.default_board(), "acme\n").unwrap();
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok && host.take_calls().is_empty(), "{out}");
    assert!(
        out.contains("claude: MCP server conde-dakai unchanged (user scope)"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn another_socket_or_a_remote_server_is_another_instance_and_without_a_board_the_name_is_conde_2() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let opts = Options::select(true, true, false, false, false);
    let exe = env.exe.display().to_string();
    // our binary serving another socket
    let theirs = json!({"type": "stdio", "command": exe, "args": ["mcp"], "env": {"CONDE_SOCK": "/elsewhere/conde.sock"}});
    claude_servers(&env, json!({"conde": theirs}));
    // a remote server under the name in Codex
    std::fs::create_dir_all(env.codex_config().parent().unwrap()).unwrap();
    std::fs::write(
        env.codex_config(),
        "[mcp_servers.conde]\nurl = \"https://conde.example/mcp\"\n",
    )
    .unwrap();
    let mut host = Fake::new(&env, &["claude"]);

    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert_eq!(host.take_calls(), [add_call(&env, "conde-2")]);
    assert!(
        out.contains(&format!(
            "({exe}, CONDE_SOCK=/elsewhere/conde.sock); this one registers as conde-2"
        )),
        "{out}"
    );
    assert!(out.contains("codex: MCP server conde belongs to another conde instance (a server that runs no local command); this one registers as conde-2"), "{out}");
    let cj: Value = serde_json::from_str(&read(&env.claude_json())).unwrap();
    assert_eq!(cj["mcpServers"]["conde"], theirs);
    assert!(
        read(&env.codex_config())
            .starts_with("[mcp_servers.conde]\nurl = \"https://conde.example/mcp\"\n")
    );
    assert!(read(&env.codex_skill_for("conde-2")).contains("tools of the `conde-2` MCP server"));
    assert!(
        !env.codex_skill().exists() && !env.claude_skill().exists(),
        "skills/conde is the other instance's"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn our_own_or_a_dead_conde_entry_is_updated_in_place() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let opts = Options::select(true, false, false, false, false);
    let exe = env.exe.display().to_string();
    enrolled(&env);
    // ours on our socket, with other args: updated under its name
    let sock = env.socket.display().to_string();
    claude_servers(
        &env,
        json!({"conde": {"type": "stdio", "command": exe, "args": ["old"], "env": {"CONDE_SOCK": sock}}}),
    );
    let mut host = Fake::new(&env, &["claude"]);
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert_eq!(
        host.take_calls(),
        [
            "claude mcp remove --scope user conde".to_string(),
            add_call(&env, "conde")
        ]
    );
    assert!(!out.contains("another conde instance"), "{out}");
    assert_eq!(
        read(&env.claude_skill()),
        setup::skill_text(
            setup::CLAUDE_SKILL,
            "conde",
            Some("dakai"),
            &["dakai".into()]
        )
    );

    // a bare command not on PATH is a dead entry: reclaimed
    claude_servers(
        &env,
        json!({"conde": {"type": "stdio", "command": "conde-gone", "args": ["mcp"]}}),
    );
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert_eq!(host.take_calls()[1], add_call(&env, "conde"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_entry_without_conde_sock_means_the_default_socket_and_a_bare_name_is_found_on_path() {
    let root = temp_root();
    let exe = root.join("bin/conde");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, "#!/bin/sh\n").unwrap();
    let base = Env {
        path: format!("/nonexistent:{}", root.join("bin").display()),
        ..env(&root, Os::Linux)
    };
    let opts = Options::select(true, false, false, false, false);
    let old_style =
        json!({"type": "stdio", "command": "conde", "args": ["mcp"], "env": {"TOKEN": "t"}});

    // our binary by its bare name, no CONDE_SOCK, and this instance on the default socket: ours,
    // updated in place to carry the socket, its other env vars kept
    claude_servers(&base, json!({"conde": old_style}));
    let mut host = Fake::new(&base, &["claude"]);
    let (ok, out) = run(&base, &opts, &mut host);
    assert!(ok, "{out}");
    assert!(!out.contains("another conde instance"), "{out}");
    let sock = base.socket.display().to_string();
    assert_eq!(
        host.take_calls(),
        [
            "claude mcp remove --scope user conde".to_string(),
            format!(
                "claude mcp add --scope user conde -e CONDE_SOCK={sock} -e TOKEN=t -- {} mcp",
                exe.display()
            )
        ]
    );
    let cj: Value = serde_json::from_str(&read(&base.claude_json())).unwrap();
    assert_eq!(
        cj["mcpServers"]["conde"]["env"],
        json!({"CONDE_SOCK": sock, "TOKEN": "t"})
    );
    let (ok, out) = verify(&base, &opts, &mut host);
    assert!(
        out.contains("ok      claude: MCP server conde registered at user scope"),
        "{ok} {out}"
    );

    // the same entry while this instance runs on another socket: it is the default socket's
    // instance, not ours
    let elsewhere = Env {
        socket: root.join("run/second.sock"),
        ..base.clone()
    };
    claude_servers(&elsewhere, json!({"conde": old_style}));
    let (ok, out) = run(&elsewhere, &opts, &mut host);
    assert!(ok, "{out}");
    assert!(out.contains("claude: MCP server conde belongs to another conde instance (conde); this one registers as conde-2"), "{out}");
    assert_eq!(host.take_calls(), [add_call(&elsewhere, "conde-2")]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn every_skill_names_the_mcp_server_in_one_rewritable_place() {
    for skill in [
        setup::CLAUDE_SKILL,
        setup::CODEX_SKILL,
        setup::ANTIGRAVITY_SKILL,
    ] {
        assert_eq!(skill.matches("tools of the `conde` MCP server").count(), 1);
        let renamed = setup::skill_text(skill, "conde-dakai", None, &[]);
        assert!(
            renamed.contains("tools of the `conde-dakai` MCP server")
                && renamed.starts_with("---\nname: conde-dakai\n")
        );
        assert_eq!(skill.matches("---\nname: conde\n").count(), 1);
    }
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn skills_name_the_enrolled_board_or_a_placeholder() {
    for skill in [
        setup::CLAUDE_SKILL,
        setup::CODEX_SKILL,
        setup::ANTIGRAVITY_SKILL,
    ] {
        let none = setup::skill_text(skill, "conde", None, &[]);
        let acme = setup::skill_text(skill, "conde", Some("acme"), &["acme".into()]);
        assert!(none.contains("(alias `<alias>`)") && none.contains("--board <alias>"));
        // two boards: the introduction lists both, the examples name the default (or first) one
        let two = setup::skill_text(
            skill,
            "conde",
            Some("dakai"),
            &["clearscale".into(), "dakai".into()],
        );
        assert!(two.contains("(aliases `clearscale`, `dakai`)") && two.contains("--board dakai"));
        assert!(!two.contains("--board clearscale"));
        for text in [&none, &two] {
            assert!(!text.contains("{board}") && !text.contains("{aliases}"));
        }
        assert!(
            acme.contains("(alias `acme`)")
                && acme.contains("acme:01M4")
                && !acme.contains("{board}")
        );
    }

    // setup writes the enrolled alias; check flags a skill with another board's text, then agrees
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let opts = Options::select(true, true, false, false, false);
    let mut host = Fake::new(&env, &["claude", "codex"]);
    enrolled(&env);
    let old = setup::skill_text(
        setup::CLAUDE_SKILL,
        "conde",
        Some("other"),
        &["other".into()],
    );
    std::fs::create_dir_all(env.claude_skill().parent().unwrap()).unwrap();
    std::fs::write(env.claude_skill(), &old).unwrap();
    let (_, out) = verify(&env, &opts, &mut host);
    assert!(
        out.contains("ISSUE   claude: skill ~/.claude/skills/conde/SKILL.md differs from what conde setup writes"),
        "{out}"
    );
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(ok, "{out}");
    for (path, skill) in [
        (env.claude_skill(), setup::CLAUDE_SKILL),
        (env.codex_skill(), setup::CODEX_SKILL),
    ] {
        assert_eq!(
            read(&path),
            setup::skill_text(skill, "conde", Some("dakai"), &["dakai".into()])
        );
    }
    let (ok, out) = verify(&env, &opts, &mut host);
    assert!(ok, "{out}");
    for want in [
        "ok      claude: skill ~/.claude/skills/conde/SKILL.md up to date",
        "ok      codex: skill ~/.codex/skills/conde/SKILL.md up to date",
    ] {
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }

    // a board sorting before dakai: without a shared default the skills name the first one;
    // --default-board is applied before they are written, so check agrees right after setup
    let cfg = conde::boards::BoardConfig {
        server: "https://acme.test".into(),
        host_id: "box".into(),
        owner: "krisz".into(),
        key: "k".into(),
    };
    conde::boards::store(&env.boards_dir().join("acme.json"), "acme", &cfg).unwrap();
    let (ok, out) = verify(&env, &opts, &mut host);
    assert!(
        !ok && out.contains("ISSUE   claude: skill ~/.claude/skills/conde/SKILL.md differs"),
        "{out}"
    );
    host.daemon.insert("board.info", Ok(board_info(true)));
    let mut with_default = opts.clone();
    with_default.boards = true;
    with_default.default_board = Some("dakai".into());
    let (ok, out) = run(&env, &with_default, &mut host);
    assert!(ok, "{out}");
    assert_eq!(
        read(&env.claude_skill()),
        setup::skill_text(
            setup::CLAUDE_SKILL,
            "conde",
            Some("dakai"),
            &["acme".into(), "dakai".into()]
        )
    );
    assert!(read(&env.codex_skill()).contains("(aliases `acme`, `dakai`)"));
    let (ok, out) = verify(&env, &with_default, &mut host);
    assert!(ok, "{out}");
    for want in [
        "ok      claude: skill ~/.claude/skills/conde/SKILL.md up to date",
        "ok      codex: skill ~/.codex/skills/conde/SKILL.md up to date",
    ] {
        assert!(out.contains(want), "missing {want:?} in:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn process_env_resolves_paths() {
    // only reads: HOME and friends of this test process, nothing is written
    let e = Env::from_process().unwrap();
    assert!(e.exe.is_absolute());
    assert_eq!(e.socket, paths::socket_path());
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn services_carry_every_relocated_directory() {
    let root = temp_root();
    for os in [Os::Linux, Os::MacOs] {
        let mut e = env(&root, os);
        e.xdg_config_home = Some(root.join("relocated-config"));
        e.xdg_data_home = Some(root.join("relocated-data"));
        e.conde_data = Some(root.join("board"));
        e.claude_config_dir = Some(root.join("relocated-claude"));
        e.codex_home = Some(root.join("relocated-codex"));
        let (unit, plist) = (setup::systemd_unit(&e), setup::launchd_plist(&e));
        for (name, dir) in [
            ("XDG_CONFIG_HOME", "relocated-config"),
            ("XDG_DATA_HOME", "relocated-data"),
            ("CONDE_DATA", "board"),
            ("CLAUDE_CONFIG_DIR", "relocated-claude"),
            ("CODEX_HOME", "relocated-codex"),
        ] {
            let path = root.join(dir).display().to_string();
            assert!(
                unit.contains(&format!("\nEnvironment=\"{name}={path}\"\n")),
                "{name} not in\n{unit}"
            );
            assert!(
                plist.contains(&format!("<key>{name}</key>\n    <string>{path}</string>")),
                "{name} not in\n{plist}"
            );
        }
    }
    // unset overrides are not invented
    let unit = setup::systemd_unit(&env(&root, Os::Linux));
    assert!(
        !unit.contains("XDG_CONFIG_HOME") && !unit.contains("CODEX_HOME"),
        "{unit}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn verify(env: &Env, opts: &Options, host: &mut Fake) -> (bool, String) {
    let mut out = Vec::new();
    let ok = setup::verify(env, opts, host, &mut out).unwrap();
    (ok, String::from_utf8(out).unwrap())
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn check_reports_each_part_and_changes_nothing() {
    let root = temp_root();
    let env = env(&root, Os::MacOs);
    let opts = Options::select(false, false, false, false, true);
    let mut host = Fake::new(&env, &["claude", "codex"]);

    let (ok, out) = verify(&env, &opts, &mut host);
    assert!(!ok, "{out}");
    assert!(out.contains("ISSUE   service: ~/Library/LaunchAgents/space.nativeai.conde.plist missing; run: conde setup"), "{out}");
    assert!(
        out.contains("ISSUE   service: the bridge does not answer on"),
        "{out}"
    );
    assert!(
        out.contains("launchd: space.nativeai.conde is not loaded"),
        "{out}"
    );
    assert!(
        out.contains("ISSUE   claude: MCP server conde not registered"),
        "{out}"
    );
    assert!(
        out.contains("ISSUE   codex: skill ~/.codex/skills/conde/SKILL.md missing"),
        "{out}"
    );
    assert!(files(&root).is_empty(), "--check wrote {:?}", files(&root));
    assert_eq!(
        host.take_calls(),
        ["launchctl print gui/501/space.nativeai.conde"]
    );

    let set = opts.clone();
    let (ok, _) = run(&env, &set, &mut host);
    assert!(ok);
    host.take_calls();
    host.alive = true;
    let (ok, out) = verify(&env, &opts, &mut host);
    assert!(ok, "{out}");
    assert!(
        out.starts_with(&format!("conde {}\n", conde::VERSION)),
        "{out}"
    );
    let exe = env.exe.display();
    for want in [
        "ok      service: ~/Library/LaunchAgents/space.nativeai.conde.plist up to date".to_string(),
        format!(
            "ok      service: the bridge answers on {}",
            env.socket.display()
        ),
        "ok      claude: skill ~/.claude/skills/conde/SKILL.md up to date".into(),
        format!("ok      claude: MCP server conde registered at user scope ({exe} mcp)"),
        "note    claude: crossSessionInbound is \"accept\"".into(),
        format!("ok      codex: MCP server conde registered in ~/.codex/config.toml ({exe} mcp)"),
        "all clear".into(),
    ] {
        assert!(out.contains(&want), "missing {want:?} in\n{out}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn check_skips_a_harness_that_is_not_installed_and_reads_toml_semantically() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    // Codex only, with a valid inline mcp_servers layout that toml_edit keeps inline
    std::fs::create_dir_all(env.codex_config().parent().unwrap()).unwrap();
    std::fs::write(
        env.codex_config(),
        "mcp_servers = { docs = { command = \"docs\" } }\n",
    )
    .unwrap();
    let mut host = Fake::new(&env, &["codex", "systemctl"]);
    host.alive = true;
    let (ok, out) = run(
        &env,
        &Options::select(false, true, false, true, false),
        &mut host,
    );
    assert!(ok, "{out}");
    assert!(
        !read(&env.codex_config()).contains("[mcp_servers.conde]"),
        "the layout stays inline"
    );

    let (ok, out) = verify(
        &env,
        &Options::select(false, false, false, false, true),
        &mut host,
    );
    assert!(ok, "{out}");
    assert!(out.contains("skip    claude: Claude Code not found on this machine; rerun conde setup after installing it"), "{out}");
    assert!(
        out.contains("ok      codex: MCP server conde registered in ~/.codex/config.toml"),
        "{out}"
    );
    assert!(
        out.contains("ok      service: the bridge answers on"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn setup_and_check_agree_on_whether_codex_is_installed() {
    let opts = Options::select(false, true, false, false, false);
    let skip =
        "skip    codex: Codex not found on this machine; rerun conde setup after installing it\n";

    // neither the binary nor ~/.codex: both skip with the same line, nothing is written
    let root = temp_root();
    let bare = env(&root, Os::Linux);
    let mut host = Fake::new(&bare, &[]);
    let (ok, out) = run(&bare, &opts, &mut host);
    assert!(
        ok && out.contains(skip) && !out.contains("codex: skill"),
        "{out}"
    );
    assert!(!root.join("home/.codex").exists(), "{:?}", files(&root));
    let (ok, out) = verify(&bare, &opts, &mut host);
    assert!(ok && out.contains(skip), "{out}");
    let _ = std::fs::remove_dir_all(&root);

    // the binary on PATH, or ~/.codex without one (installed where PATH does not reach)
    for (on_path, dir) in [(&["codex"][..], false), (&[][..], true)] {
        let root = temp_root();
        let env = env(&root, Os::Linux);
        if dir {
            std::fs::create_dir_all(root.join("home/.codex")).unwrap();
        }
        let mut host = Fake::new(&env, on_path);
        let (ok, out) = run(&env, &opts, &mut host);
        assert!(ok && !out.contains("skip"), "{out}");
        assert!(
            out.contains("codex: added MCP server conde to ~/.codex/config.toml"),
            "{out}"
        );
        assert_eq!(
            read(&env.codex_skill()),
            setup::skill_text(setup::CODEX_SKILL, "conde", None, &[])
        );
        let (ok, out) = verify(&env, &opts, &mut host);
        assert!(ok && !out.contains("skip"), "{out}");
        assert!(
            out.contains("ok      codex: skill ~/.codex/skills/conde/SKILL.md up to date"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn antigravity_gets_one_plugin_of_its_own() {
    let opts = Options::select(false, false, true, false, false);
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let skip = "skip    antigravity: Antigravity CLI not found on this machine; rerun conde setup after installing it\n";
    let mut host = Fake::new(&env, &[]);
    for (ok, out) in [run(&env, &opts, &mut host), verify(&env, &opts, &mut host)] {
        assert!(ok && out.contains(skip), "{out}");
    }
    assert!(!root.join("home/.gemini").exists());

    let mut host = Fake::new(&env, &["agy"]);
    let (ok, out) = verify(&env, &opts, &mut host);
    assert!(!ok && out.contains("ISSUE   antigravity: plugin ~/.gemini/config/plugins/conde/plugin.json missing; run: conde setup"), "{out}");
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(
        ok && out.contains(
            "antigravity: plugin wrote ~/.gemini/config/plugins/conde (skill, MCP server, hook)\n"
        ),
        "{out}"
    );
    assert!(host.take_calls().is_empty());
    let plugin = env.antigravity_plugin("conde");
    let json = |f: &str| serde_json::from_str::<Value>(&read(&plugin.join(f))).unwrap();
    assert_eq!(json("plugin.json")["name"], "conde");
    let server = &json("mcp_config.json")["mcpServers"]["conde"];
    assert_eq!(server["command"], env.exe.to_str().unwrap());
    assert_eq!(server["args"], json!(["mcp"]));
    assert_eq!(server["env"]["CONDE_SOCK"], env.socket.to_str().unwrap());
    assert_eq!(server["tools"]["send"], json!({"eager": true}));
    assert_eq!(
        json("hooks.json")["conde-route"]["PreInvocation"][0]["command"],
        format!("'{}' antigravity-hook", env.exe.display())
    );
    assert!(read(&plugin.join("skills/conde/SKILL.md")).contains("(`agy --conversation <id>`)"));
    let (ok, out) = verify(&env, &opts, &mut host);
    assert!(
        ok && out.contains("ok      antigravity: plugin ~/.gemini/config/plugins/conde (skill, MCP server, hook) up to date"),
        "{out}"
    );
    let before = files(&root);
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(
        ok && out.contains("antigravity: plugin unchanged "),
        "{out}"
    );
    assert_eq!(files(&root), before);

    // a plugin of that name that is not conde's stays
    let manifest = "{\"name\": \"conde\", \"mine\": true}";
    std::fs::remove_dir_all(&plugin).unwrap();
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("plugin.json"), manifest).unwrap();
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(
        ok && out.contains("plugin conde belongs to another conde instance")
            && out.contains("plugin wrote ~/.gemini/config/plugins/conde-2 "),
        "{out}"
    );
    assert_eq!(read(&plugin.join("plugin.json")), manifest);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn setup_and_check_agree_on_whether_claude_code_is_installed() {
    let opts = Options::select(true, false, false, false, false);
    let skip = "skip    claude: Claude Code not found on this machine; rerun conde setup after installing it\n";

    // neither the binary nor ~/.claude: both skip with the same line, nothing is written
    let root = temp_root();
    let bare = env(&root, Os::Linux);
    let mut host = Fake::new(&bare, &[]);
    let (ok, out) = run(&bare, &opts, &mut host);
    assert!(
        ok && out.contains(skip) && !out.contains("claude: skill"),
        "{out}"
    );
    assert!(
        files(&root).is_empty() && !root.join("home/.claude").exists(),
        "{:?}",
        files(&root)
    );
    let (ok, out) = verify(&bare, &opts, &mut host);
    assert!(ok && out.contains(skip), "{out}");
    let _ = std::fs::remove_dir_all(&root);

    // the binary on PATH, or ~/.claude or ~/.claude.json without one (installed where PATH
    // does not reach)
    for (on_path, marker) in [
        (&["claude"][..], None),
        (&[][..], Some(".claude")),
        (&[][..], Some(".claude.json")),
    ] {
        let root = temp_root();
        let env = env(&root, Os::Linux);
        match marker {
            Some(".claude") => std::fs::create_dir_all(root.join("home/.claude")).unwrap(),
            Some(file) => std::fs::write(root.join("home").join(file), "{}").unwrap(),
            None => {}
        }
        let mut host = Fake::new(&env, on_path);
        let (ok, out) = run(&env, &opts, &mut host);
        assert!(ok && !out.contains("skip"), "{out}");
        assert_eq!(
            read(&env.claude_skill()),
            setup::skill_text(setup::CLAUDE_SKILL, "conde", None, &[])
        );
        let (ok, out) = verify(&env, &opts, &mut host);
        assert!(ok && !out.contains("skip"), "{out}");
        assert!(
            out.contains("ok      claude: MCP server conde registered at user scope"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn an_exited_job_is_not_a_running_bridge() {
    let root = temp_root();
    let opts = Options::select(false, false, false, true, false);

    // launchd still has the job loaded, but it exited and nobody answers
    let mac = env(&root, Os::MacOs);
    let mut host = Fake::new(&mac, &[]);
    host.launchd_loaded = true;
    host.print_out =
        "gui/501/space.nativeai.conde = {\n\tstate = not running\n\tlast exit code = 1\n}\n".into();
    let (ok, out) = verify(&mac, &opts, &mut host);
    assert!(!ok, "{out}");
    assert!(
        out.contains("ISSUE   service: the bridge does not answer on"),
        "{out}"
    );
    assert!(
        out.contains("launchd: state = not running, last exit code = 1"),
        "{out}"
    );

    // systemd: the unit failed
    let linux = env(&root, Os::Linux);
    let mut host = Fake::new(&linux, &["systemctl"]);
    host.show_out = "ActiveState=failed\nExecMainStatus=1\n".into();
    let (ok, out) = verify(&linux, &opts, &mut host);
    assert!(!ok, "{out}");
    assert!(
        out.contains("systemd: ActiveState=failed, ExecMainStatus=1"),
        "{out}"
    );
    assert!(host.calls.contains(
        &"systemctl --user show -p ActiveState,ExecMainStatus conde.service".to_string()
    ));

    // a bridge that answers is ok whatever the manager says
    host.alive = true;
    let (_, out) = verify(&linux, &opts, &mut host);
    assert!(
        out.contains("ok      service: the bridge answers on"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn the_real_probe_needs_an_answer_within_the_timeout() {
    use std::os::unix::net::UnixListener;
    let root = temp_root();
    let mut sys = setup::System;
    let missing = root.join("nothing.sock");
    assert!(sys.reach(&missing).is_err());

    // accepts but never answers: refused after the bounded wait
    let silent = root.join("silent.sock");
    let listener = UnixListener::bind(&silent).unwrap();
    let hold = std::thread::spawn(move || {
        let (conn, _) = listener.accept().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(3));
        drop(conn);
    });
    let started = std::time::Instant::now();
    let err = sys.reach(&silent).unwrap_err();
    assert!(err.contains("no answer within"), "{err}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    hold.join().unwrap();

    // closes at once (the macOS release-run symptom)
    let closing = root.join("closing.sock");
    let listener = UnixListener::bind(&closing).unwrap();
    let hold = std::thread::spawn(move || drop(listener.accept().unwrap()));
    let err = sys.reach(&closing).unwrap_err();
    hold.join().unwrap();
    assert!(
        err.contains("closed") || err.contains("Broken pipe") || err.contains("reset"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// --- the host's boards (DESIGN-v2 §7, §9) -----------------------------------------------------

fn board_info(mailbox_only: bool) -> Value {
    json!({"name": "dakai", "owner": "krisz", "host": "box", "mailbox_only": mailbox_only})
}

fn preview() -> Value {
    json!({"rows": [
        {"agent_id": "01DESK", "name": "desk", "address": "claude:5f2c@box", "pin": "claude:5f2c@box", "candidate": true,
         "evidence": [{"via": "dm", "with": "balazs/relay", "source": "later", "messages": 4, "last_at": "2026-10-09T10:00:00Z"},
                      {"via": "channel", "with": "#lobby", "source": "imported", "messages": 1, "last_at": "2026-10-01T08:00:00Z"}]},
        {"agent_id": "01LANE", "name": "lane.v0", "address": "codex:th-7@box", "pin": null, "candidate": false, "evidence": []}]})
}

fn manifest(published: &[&str]) -> Value {
    let row = |id: &str, name: &str, addr: &str| {
        let p = if published.contains(&name) {
            json!({"mailbox_id": id, "route_generation": 2})
        } else {
            Value::Null
        };
        json!({"agent_id": id, "name": name, "address": addr, "pin": null, "published": p})
    };
    json!({"bindings": [row("01DESK", "desk", "claude:5f2c@box"), row("01LANE", "lane.v0", "codex:th-7@box")],
           "conflicts": [{"name": "lane.v0", "address": "codex:th-7@box"}],
           "moved": [{"name": "desk.kond", "to": "desk", "address": "claude:5f2c@box"}]})
}

fn enrolled(env: &Env) {
    let path = env.boards_dir().join("dakai.json");
    let cfg = conde::boards::BoardConfig {
        server: "https://conde.test".into(),
        host_id: "box".into(),
        owner: "krisz".into(),
        key: "k".into(),
    };
    conde::boards::store(&path, "dakai", &cfg).unwrap();
}

fn ops(host: &Fake) -> Vec<(String, Option<String>, Value)> {
    host.daemon_calls.clone()
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn an_enrolled_v1_host_moves_its_credential_and_the_human_reviews_its_names() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let cred = env.v1_credential();
    std::fs::create_dir_all(cred.parent().unwrap()).unwrap();
    conde::credentials::store(
        &cred,
        &conde::credentials::Credentials {
            server: "https://conde.test".into(),
            host_id: "box".into(),
            key: "k1".into(),
        },
    )
    .unwrap();
    let mut host = Fake::new(&env, &["systemctl"]);
    host.info = Some(Ok(serde_json::from_value(board_info(false)).unwrap()));
    host.daemon.insert("board.info", Ok(board_info(false)));
    host.daemon.insert("host.migrate_preview", Ok(preview()));
    host.daemon
        .insert("host.migrate_v2", Ok(manifest(&["desk"])));
    host.answers = ["", "y", "dakai"].map(String::from).into();

    let (ok, out) = run(
        &env,
        &Options::select(false, false, false, false, false),
        &mut host,
    );
    assert!(ok, "{out}");
    // the move: under the advertised alias, pinned to the reported account, before the service restarts
    assert!(!cred.exists());
    let stored = conde::boards::load(&env.boards_dir().join("dakai.json")).unwrap();
    assert_eq!(
        (
            stored.server.as_str(),
            stored.owner.as_str(),
            stored.host_id.as_str(),
            stored.key.as_str()
        ),
        ("https://conde.test", "krisz", "box", "k1")
    );
    let moved = out.find("boards: moved the v1 credential ~/.config/conde/credentials to ~/.config/conde/boards/dakai.json (board dakai, account krisz, host box)").expect(&out);
    assert!(moved < out.find("service: ").unwrap(), "{out}");
    // the preview: candidates with their evidence, the rest in one line
    for line in [
        "boards: dakai: host box (account krisz) still has 2 names bound from v1. A candidate (*) has messages with another owner's agents; history alone is not consent, so you choose:\n",
        "  * desk  claude:5f2c@box  pinned\n      dm with balazs/relay: 4 messages, last 2026-10-09 (since the import)\n      posts in #lobby: 1 messages, last 2026-10-01 (imported from kond)\n",
        "  no messages with another owner's agents (1): lane.v0\n",
        "boards: dakai: switched to v2; published: desk; on this host's local board only: 1 names\n",
        "boards: dakai: lane.v0 kept its local binding (a live session holds it); its former address codex:th-7@box is in conde doctor\n",
        "boards: dakai: session claude:5f2c@box moved from the local name desk.kond to desk; desk.kond keeps its messages, unbound\n",
        "boards: default board for names and channels: dakai\n",
    ] {
        assert!(out.contains(line), "missing {line:?} in\n{out}");
    }
    assert_eq!(
        host.prompts[1],
        "boards: dakai: publish desk; the other 1 names move to this host's local board only. Apply? [y/N] "
    );
    assert!(
        host.prompts[2].contains("Default board (local, dakai) [local]: "),
        "{:?}",
        host.prompts
    );
    let dakai = Some("dakai".to_string());
    assert_eq!(
        ops(&host),
        [
            ("board.info".to_string(), dakai.clone(), json!({})),
            ("host.migrate_preview".into(), dakai.clone(), json!({})),
            (
                "host.migrate_v2".into(),
                dakai,
                json!({"publish": ["01DESK"]})
            ),
        ]
    );
    assert_eq!(read(&env.default_board()), "dakai\n");
    let _ = std::fs::remove_dir_all(&root);
}

/// `conde login` runs setup unattended: at a terminal too, no question is asked, the default
/// board stays as it is and an earlier host's names stay unpublished, as in an agent's shell.
#[test]
fn unattended_setup_asks_nothing_at_a_terminal() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    enrolled(&env);
    let mut host = Fake::new(&env, &[]);
    host.daemon.insert("board.info", Ok(board_info(false)));
    host.daemon.insert("host.migrate_preview", Ok(preview()));
    host.daemon
        .insert("host.migrate_v2", Ok(manifest(&["desk"])));
    host.answers = ["candidates", "y", "dakai"].map(String::from).into();
    let mut out = Vec::new();
    let ok = setup::run(
        &env,
        &Options::select(false, false, false, false, false),
        &mut setup::Unattended(&mut host),
        &mut out,
    )
    .unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(ok, "{out}");
    assert!(host.prompts.is_empty(), "{:?}", host.prompts);
    assert_eq!(host.answers.len(), 3);
    assert!(
        out.contains("boards: default board for names and channels: local (to change it: conde setup --default-board <alias>)\n"),
        "{out}"
    );
    assert!(
        !ops(&host).iter().any(|(op, _, _)| op == "host.migrate_v2"),
        "nothing applied"
    );
    assert!(!env.default_board().exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// An agent runs setup from its shell: without a --publish flag nothing is published and the
/// board stays not migrated; setup finishes its other parts and names the four flags.
#[test]
fn without_an_instruction_nothing_is_published() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    enrolled(&env);
    let mut host = Fake::new(&env, &[]);
    host.daemon.insert("board.info", Ok(board_info(false)));
    host.daemon.insert("host.migrate_preview", Ok(preview()));
    host.daemon
        .insert("host.migrate_v2", Ok(manifest(&["desk"])));
    let (ok, out) = run(
        &env,
        &Options::select(false, false, false, false, false),
        &mut host,
    );
    assert!(ok, "{out}");
    for line in [
        "boards: dakai: host box (account krisz) still has 2 names bound from v1. A candidate (*) has messages with another owner's agents:\n",
        "  * desk  claude:5f2c@box  pinned\n",
        "boards: dakai: not a terminal and no --publish flag; nothing changes until you run conde setup (or conde boards --migrate dakai) with --publish <name,...>, --publish-candidates, --publish-all or --publish-none\n",
        "boards: default board for names and channels: local (to change it: conde setup --default-board <alias>)\n",
    ] {
        assert!(out.contains(line), "missing {line:?} in\n{out}");
    }
    assert!(host.prompts.is_empty(), "{:?}", host.prompts);
    assert!(
        !ops(&host).iter().any(|(op, _, _)| op == "host.migrate_v2"),
        "nothing applied"
    );
    assert!(!env.default_board().exists());

    // the explicit review without an instruction applies nothing either, and fails
    let mut sink = Vec::new();
    assert!(!setup::migrate_review(&env, &mut host, &mut sink, "dakai", true, None).unwrap());
    assert!(
        !ops(&host).iter().any(|(op, _, _)| op == "host.migrate_v2"),
        "nothing applied"
    );
    // the flag sets the default without asking
    let mut opts = Options::select(false, false, false, false, false);
    opts.default_board = Some("dakai".into());
    let (_, out) = run(&env, &opts, &mut host);
    assert!(
        out.contains("boards: default board for names and channels: dakai\n"),
        "{out}"
    );
    assert_eq!(read(&env.default_board()), "dakai\n");
    let _ = std::fs::remove_dir_all(&root);
}

/// `--publish <names>`, `--publish-candidates`, `--publish-all`, `--publish-none`: each
/// decides without a prompt, even at a terminal; a name the board does not have applies
/// nothing.
#[test]
fn each_publish_flag_decides_the_switch() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    enrolled(&env);
    let cases = [
        (
            Publish::Names(vec!["lane.v0".into(), "krisz/desk".into()]),
            json!(["01LANE", "01DESK"]),
            "--publish lane.v0,krisz/desk publishes lane.v0, desk; the other 0 names",
        ),
        (
            Publish::Candidates,
            json!(["01DESK"]),
            "--publish-candidates publishes desk; the other 1 names",
        ),
        (
            Publish::All,
            json!(["01DESK", "01LANE"]),
            "--publish-all publishes desk, lane.v0; the other 0 names",
        ),
        (
            Publish::Nothing,
            json!([]),
            "--publish-none publishes nothing; the other 2 names",
        ),
    ];
    for (choice, ids, line) in cases {
        let mut host = Fake::new(&env, &[]);
        host.daemon.insert("board.info", Ok(board_info(false)));
        host.daemon.insert("host.migrate_preview", Ok(preview()));
        host.daemon.insert("host.migrate_v2", Ok(manifest(&[])));
        // a terminal is there, and nobody is asked
        host.answers = ["unused"].map(String::from).into();
        let mut out = Vec::new();
        assert!(
            setup::migrate_review(&env, &mut host, &mut out, "dakai", true, Some(&choice)).unwrap()
        );
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains(&format!(
                "boards: dakai: {line} move to this host's local board only\n"
            )),
            "{choice:?}: {out}"
        );
        assert!(
            out.contains("to change it later: conde publish <name> --board dakai"),
            "{out}"
        );
        assert!(host.prompts.is_empty(), "{choice:?}: {:?}", host.prompts);
        assert_eq!(
            ops(&host).last().unwrap().2,
            json!({"publish": ids}),
            "{choice:?}"
        );
    }

    // setup takes the flag for every enrolled board's review
    let mut host = Fake::new(&env, &[]);
    host.daemon.insert("board.info", Ok(board_info(false)));
    host.daemon.insert("host.migrate_preview", Ok(preview()));
    host.daemon.insert("host.migrate_v2", Ok(manifest(&[])));
    let mut opts = Options::select(false, false, false, false, false);
    opts.publish = Some(Publish::Nothing);
    let (ok, out) = run(&env, &opts, &mut host);
    assert!(
        ok && out.contains("boards: dakai: --publish-none publishes nothing"),
        "{out}"
    );
    assert_eq!(ops(&host).last().unwrap().2, json!({"publish": []}));

    // an unknown name: nothing applied, and the review failed
    let mut host = Fake::new(&env, &[]);
    host.daemon.insert("board.info", Ok(board_info(false)));
    host.daemon.insert("host.migrate_preview", Ok(preview()));
    let mut out = Vec::new();
    let names = Publish::Names(vec!["desk".into(), "nope".into()]);
    assert!(
        !setup::migrate_review(&env, &mut host, &mut out, "dakai", false, Some(&names)).unwrap()
    );
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("boards: dakai: not migrated: not names of host box on dakai: nope; until then dakai stays local-only on this host"), "{out}");
    assert!(
        !ops(&host).iter().any(|(op, _, _)| op == "host.migrate_v2"),
        "nothing applied"
    );
    // also where the board has no names at all
    host.daemon
        .insert("host.migrate_preview", Ok(json!({"rows": []})));
    let mut out = Vec::new();
    assert!(
        !setup::migrate_review(&env, &mut host, &mut out, "dakai", false, Some(&names)).unwrap()
    );
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("not names of host box on dakai: desk, nope")
    );
    assert!(
        !ops(&host).iter().any(|(op, _, _)| op == "host.migrate_v2"),
        "nothing applied"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_review_takes_names_none_or_declines() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    enrolled(&env);
    let mut host = Fake::new(&env, &[]);
    host.daemon.insert("board.info", Ok(board_info(false)));
    host.daemon.insert("host.migrate_preview", Ok(preview()));
    host.daemon.insert("host.migrate_v2", Ok(manifest(&[])));

    // an unknown name is asked again; a "no" applies nothing
    host.answers = ["nope", "lane.v0 desk", "n"].map(String::from).into();
    let mut out = Vec::new();
    assert!(setup::migrate_review(&env, &mut host, &mut out, "dakai", true, None).unwrap());
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains("boards: dakai: not names of this host: nope\n"),
        "{out}"
    );
    assert!(
        out.contains("boards: dakai: not migrated (declined)"),
        "{out}"
    );
    assert_eq!(
        host.prompts[2],
        "boards: dakai: publish lane.v0, desk; the other 0 names move to this host's local board only. Apply? [y/N] "
    );
    assert!(!ops(&host).iter().any(|(op, _, _)| op == "host.migrate_v2"));

    // none: the host switches with nothing published
    host.answers = ["none", "yes"].map(String::from).into();
    let mut out = Vec::new();
    assert!(setup::migrate_review(&env, &mut host, &mut out, "dakai", true, None).unwrap());
    assert!(
        String::from_utf8(out).unwrap().contains(
            "switched to v2; published: nothing; on this host's local board only: 2 names"
        )
    );
    assert_eq!(ops(&host).last().unwrap().2, json!({"publish": []}));
    let _ = std::fs::remove_dir_all(&root);
}

/// A switch the board applied and the daemon finished on board.info (after the human freed a
/// session): its result, the moved binding included, is printed like a fresh switch.
#[test]
fn a_switch_finished_on_board_info_prints_its_result() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    enrolled(&env);
    let mut host = Fake::new(&env, &[]);
    let mut info = board_info(true);
    info["migration"] = manifest(&["desk"]);
    host.daemon.insert("board.info", Ok(info));
    let mut out = Vec::new();
    assert!(setup::migrate_review(&env, &mut host, &mut out, "dakai", true, None).unwrap());
    let text = String::from_utf8(out).unwrap();
    assert_eq!(
        text,
        "boards: dakai: switched to v2; published: desk; on this host's local board only: 1 names\n\
         boards: dakai: lane.v0 kept its local binding (a live session holds it); its former address codex:th-7@box is in conde doctor\n\
         boards: dakai: session claude:5f2c@box moved from the local name desk.kond to desk; desk.kond keeps its messages, unbound\n\
         boards: dakai: host box (account krisz) is on v2; publish names with: conde publish <name> --board dakai\n"
    );
    assert_eq!(ops(&host).len(), 1, "no second migrate call");
}

#[test]
fn a_migrated_host_is_not_reviewed_and_an_empty_one_switches_with_nothing_published() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    enrolled(&env);
    let mut host = Fake::new(&env, &[]);
    host.daemon.insert("board.info", Ok(board_info(true)));
    let mut out = Vec::new();
    assert!(setup::migrate_review(&env, &mut host, &mut out, "dakai", true, None).unwrap());
    let text = String::from_utf8(out).unwrap();
    assert_eq!(
        text,
        "boards: dakai: host box (account krisz) is on v2; publish names with: conde publish <name> --board dakai\n"
    );
    assert_eq!(ops(&host).len(), 1);

    host.daemon.insert("board.info", Ok(board_info(false)));
    host.daemon
        .insert("host.migrate_preview", Ok(json!({"rows": []})));
    host.daemon
        .insert("host.migrate_v2", Ok(json!({"bindings": []})));
    let mut out = Vec::new();
    assert!(setup::migrate_review(&env, &mut host, &mut out, "dakai", false, None).unwrap());
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("no names of host box are bound there; switching it to v2 publishes nothing"),
        "{text}"
    );
    assert!(host.prompts.is_empty(), "nothing to decide, nobody asked");
    assert_eq!(ops(&host).last().unwrap().0, "host.migrate_v2");

    // a daemon that does not answer leaves the board local-only and says how to resume
    host.daemon.clear();
    let mut out = Vec::new();
    assert!(!setup::migrate_review(&env, &mut host, &mut out, "dakai", false, None).unwrap());
    assert!(String::from_utf8(out).unwrap().contains("boards: dakai: not reached through the daemon (unknown op board.info); until then dakai stays local-only"));
    let _ = std::fs::remove_dir_all(&root);
}

// a Linux or macOS machine: a Windows host cannot spell its paths
#[cfg(unix)]
#[test]
fn check_reports_the_boards() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let cred = env.v1_credential();
    std::fs::create_dir_all(cred.parent().unwrap()).unwrap();
    std::fs::write(&cred, "{}").unwrap();
    enrolled(&env);
    let mut host = Fake::new(&env, &[]);
    let opts = Options {
        boards: true,
        ..Options::default()
    };
    let (ok, out) = verify(&env, &opts, &mut host);
    assert!(!ok, "{out}");
    assert!(out.contains("ISSUE   boards: the v1 credential ~/.config/conde/credentials is not moved to boards/ yet; run: conde setup\n"), "{out}");
    assert!(
        out.contains("ok      boards: dakai: https://conde.test as host box (account krisz)\n"),
        "{out}"
    );
    assert!(
        out.contains("ok      boards: default board for names and channels: local\n"),
        "{out}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The binary was replaced under a running bridge that knows boards: `setup --check` names the
/// running build as an issue, and `setup` restarts the service; the same build, or a bridge
/// that cannot be asked, is left alone.
#[test]
fn a_running_bridge_of_another_build_is_reported_and_restarted() {
    for os in [Os::Linux, Os::MacOs, Os::Windows] {
        let root = temp_root();
        let env = if os == Os::Windows {
            windows_env(&root)
        } else {
            env(&root, os)
        };
        let opts = Options::select(false, false, false, true, false);
        let mut host = Fake::new(&env, &["systemctl"]);
        run(&env, &opts, &mut host);
        host.take_calls();
        host.alive = true;
        host.launchd_loaded = true;
        host.daemon
            .insert("board.list", Ok(json!({"boards": [{"board": "local"}]})));
        let restarted = |host: &mut Fake| {
            let calls = host.take_calls();
            match os {
                Os::Linux => calls.contains(&"systemctl --user restart conde.service".to_string()),
                Os::MacOs => calls
                    .contains(&"launchctl kickstart -k gui/501/space.nativeai.conde".to_string()),
                Os::Windows => calls.ends_with(&[
                    "schtasks /End /TN conde".to_string(),
                    QUERY_CSV.into(),
                    "schtasks /Run /TN conde".to_string(),
                    QUERY_CSV.into(),
                ]),
            }
        };

        host.daemon.insert(
            "doctor",
            Ok(json!({"checks": [], "issues": 0, "build": "0.1.0 (0000000 2026-01-01)"})),
        );
        let (ok, out) = verify(&env, &opts, &mut host);
        assert!(!ok, "{out}");
        assert!(out.contains(&format!(
            "ISSUE   service: the bridge runs another build (0.1.0 (0000000 2026-01-01)) than this binary ({}); run: conde setup (it restarts the bridge)\n",
            conde::VERSION
        )), "{out}");
        let (ok, out) = run(&env, &opts, &mut host);
        assert!(ok, "{out}");
        assert!(out.contains(&format!(
            "service: the running bridge runs another build (0.1.0 (0000000 2026-01-01)) than this binary ({}); restarting it",
            conde::VERSION
        )), "{out}");
        assert!(restarted(&mut host), "{os:?}");

        // too old to report a build: the same
        host.daemon
            .insert("doctor", Ok(json!({"checks": [], "issues": 0})));
        let (ok, out) = verify(&env, &opts, &mut host);
        assert!(
            !ok && out
                .contains("ISSUE   service: the bridge does not report its build (older than "),
            "{out}"
        );
        let (_, out) = run(&env, &opts, &mut host);
        assert!(
            out.contains("service: the running bridge does not report its build"),
            "{out}"
        );
        assert!(restarted(&mut host), "{os:?}");

        // this build: reported as fine, not restarted
        host.daemon.insert(
            "doctor",
            Ok(json!({"checks": [], "issues": 0, "build": conde::VERSION})),
        );
        let (_, out) = verify(&env, &opts, &mut host);
        assert!(
            out.contains(&format!(
                "ok      service: the bridge runs this build ({})\n",
                conde::VERSION
            )),
            "{out}"
        );
        let (_, out) = run(&env, &opts, &mut host);
        assert!(!out.contains("restarting"), "{out}");
        assert!(
            !host
                .take_calls()
                .iter()
                .any(|c| c.contains("restart") || c.contains("-k") || c.contains("/End"))
        );

        // a bridge that does not answer doctor: no claim either way
        host.daemon.remove("doctor");
        let (_, out) = verify(&env, &opts, &mut host);
        assert!(
            !out.contains("the bridge runs") && !out.contains("report its build"),
            "{out}"
        );
        let (_, out) = run(&env, &opts, &mut host);
        assert!(!out.contains("restarting"), "{out}");
        assert!(
            !host
                .take_calls()
                .iter()
                .any(|c| c.contains("restart") || c.contains("-k") || c.contains("/End"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// The linger hint is printed only when it may matter: linger off, loginctl missing, or loginctl
/// not answering; not when systemd already keeps the user's services running.
#[test]
fn the_linger_hint_appears_only_when_linger_is_off() {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    let opts = Options::select(false, false, false, true, false);
    let hint =
        "service: without a desktop login session, also run: loginctl enable-linger \"$USER\"";
    for (on_path, linger, shown) in [
        (&["systemctl", "loginctl"][..], Some("yes"), false),
        (&["systemctl", "loginctl"][..], Some("Linger=yes"), false),
        (&["systemctl", "loginctl"][..], Some("no"), true),
        (&["systemctl", "loginctl"][..], None, true),
        (&["systemctl"][..], Some("yes"), true),
    ] {
        let mut host = Fake::new(&env, on_path);
        host.linger = linger;
        let (ok, out) = run(&env, &opts, &mut host);
        assert!(ok, "{out}");
        assert_eq!(out.contains(hint), shown, "{on_path:?} {linger:?}: {out}");
        if on_path.contains(&"loginctl") {
            // the environment's uid (501), not this process's
            assert!(
                host.take_calls()
                    .contains(&"loginctl show-user 501 --property=Linger --value".to_string())
            );
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_running_bridge_that_predates_boards_is_restarted() {
    for os in [Os::Linux, Os::MacOs, Os::Windows] {
        let root = temp_root();
        let env = if os == Os::Windows {
            windows_env(&root)
        } else {
            env(&root, os)
        };
        let opts = Options::select(false, false, false, true, false);
        let mut host = Fake::new(&env, &["systemctl"]);
        run(&env, &opts, &mut host);
        host.take_calls();
        // the unit is unchanged, the old binary still answers: no board.list
        host.alive = true;
        host.launchd_loaded = true;
        let (ok, out) = run(&env, &opts, &mut host);
        assert!(ok, "{out}");
        assert!(
            out.contains(
                "service: the running bridge predates boards (an older conde); restarting it"
            ),
            "{out}"
        );
        let calls = host.take_calls();
        let restarted = match os {
            Os::Linux => calls.contains(&"systemctl --user restart conde.service".to_string()),
            Os::MacOs => {
                calls.contains(&"launchctl kickstart -k gui/501/space.nativeai.conde".to_string())
            }
            Os::Windows => calls.ends_with(&[
                "schtasks /End /TN conde".to_string(),
                QUERY_CSV.into(),
                "schtasks /Run /TN conde".to_string(),
                QUERY_CSV.into(),
            ]),
        };
        assert!(restarted, "{calls:?}");
        // a bridge that knows boards is left running
        host.daemon
            .insert("board.list", Ok(json!({"boards": [{"board": "local"}]})));
        let (_, out) = run(&env, &opts, &mut host);
        assert!(!out.contains("restarting"), "{out}");
        assert!(
            !host
                .take_calls()
                .iter()
                .any(|c| c.contains("restart") || c.contains("-k") || c.contains("/End"))
        );
        // until a board is enrolled that it has not loaded
        if os == Os::Linux {
            enrolled(&env);
            let (_, out) = run(&env, &opts, &mut host);
            assert!(
                out.contains(
                    "service: the running bridge started before dakai was enrolled; restarting it"
                ),
                "{out}"
            );
            assert!(
                host.take_calls()
                    .contains(&"systemctl --user restart conde.service".to_string())
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// The bounded run setup uses for the loginctl probe: a program that does not answer is killed
/// at the deadline, and the call fails (setup then shows the hint).
#[cfg(unix)]
#[test]
fn a_bounded_probe_that_hangs_is_cut_off() {
    use conde::setup::Host as _;
    let t = std::time::Instant::now();
    let r =
        conde::setup::System.run_bounded("sleep", &["30"], std::time::Duration::from_millis(300));
    let Err(e) = r else {
        panic!("a hanging program must not answer")
    };
    assert!(e.to_string().contains("did not answer within"), "{e}");
    assert!(
        t.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        t.elapsed()
    );
    let r = conde::setup::System
        .run_bounded("echo", &["yes"], std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!((r.ok, r.stdout.trim()), (true, "yes"));

    // A program that exits but leaves a descendant holding its output: answered within the
    // limit all the same (the sleep's pid comes back as the output, and is cleaned up by it).
    let t = std::time::Instant::now();
    let r = conde::setup::System.run_bounded(
        "sh",
        &["-c", "sleep 30 & echo $!"],
        std::time::Duration::from_millis(300),
    );
    let elapsed = t.elapsed();
    let r = r.expect("the program itself exited at once");
    let pid = r.stdout.trim().to_string();
    let _ = std::process::Command::new("kill").arg(&pid).status();
    assert!(
        elapsed < std::time::Duration::from_millis(1000),
        "took {elapsed:?}"
    );
    assert!(pid.parse::<u32>().is_ok(), "{pid:?}");
}

/// What the service manager reports for a loaded bridge that runs `exe`: `systemctl --user show
/// conde.service -p ExecStart` (systemd 25x) or `launchctl print gui/<uid>/<label>` (macOS 15).
fn loaded(os: Os, exe: &Path) -> String {
    let exe = exe.display();
    match os {
        Os::Linux => format!(
            "ExecStart={{ path={exe} ; argv[]={exe} daemon ; ignore_errors=no ; start_time=[n/a] ; \
             stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }}\n"
        ),
        _ => format!(
            "gui/501/{label} = {{\n\tactive count = 1\n\tpath = /Users/x/Library/LaunchAgents/{label}.plist\n\
             \ttype = LaunchAgent\n\tstate = running\n\n\tprogram = {exe}\n\targuments = {{\n\t\t{exe}\n\
             \t\tdaemon\n\t}}\n\n\tpid = 4242\n}}\n",
            label = setup::LAUNCHD_LABEL
        ),
    }
}

/// `conde update` restarts the bridge service only when the service manager's loaded program is
/// the file just updated (directly or through a symlink). The unit file on disk is a pre-check
/// only: a drop-in, a unit changed without daemon-reload or an agent loaded from another plist can
/// run another binary, and then the bridge is left running and the human is told.
#[test]
fn update_restarts_the_service_only_when_it_runs_the_updated_binary() {
    let restart = |env: &Env, host: &mut Fake, updated: &Path| {
        let mut out = Vec::new();
        let r = setup::restart_service(env, host, &mut out, updated);
        (
            r.map_err(|e| format!("{e:#}")),
            String::from_utf8(out).unwrap(),
        )
    };
    let put = |p: &Path, text: &str| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    let runs_other = |path: &Path| {
        format!(
            "the bridge service runs {}, not the updated binary; run conde setup to point it here",
            path.display()
        )
    };

    for os in [Os::Linux, Os::MacOs] {
        let root = temp_root();
        let env = env(&root, os);
        put(&env.exe, "the updated conde");
        let service = match os {
            Os::Linux => env.systemd_unit(),
            _ => env.launchd_plist(),
        };
        let unit_for = |exe: &Path| {
            let e = Env {
                exe: exe.to_path_buf(),
                ..env.clone()
            };
            match os {
                Os::Linux => setup::systemd_unit(&e),
                _ => setup::launchd_plist(&e),
            }
        };
        let restart_call = match os {
            Os::Linux => "systemctl --user restart conde.service".to_string(),
            _ => format!("launchctl kickstart -k gui/501/{}", setup::LAUNCHD_LABEL),
        };
        let mut host = Fake::new(&env, &["systemctl"]);
        host.launchd_loaded = true;
        // what the manager has loaded: `systemctl show` on Linux, `launchctl print` on macOS
        let manager = |host: &mut Fake, text: String| match os {
            Os::Linux => host.show_out = text,
            _ => host.print_out = text,
        };
        let restarted = |host: &mut Fake| host.take_calls().contains(&restart_call);
        let other = root.join("other/conde");
        put(&other, "another conde");
        let gone = root.join("gone/conde");

        let (r, out) = restart(&env, &mut host, &env.exe);
        assert!(
            r.is_ok() && out.contains("no bridge service installed"),
            "{os:?}: {out}"
        );
        assert!(host.take_calls().is_empty(), "{os:?}");

        // the file and the manager both name the updated binary: restarted
        put(&service, &unit_for(&env.exe));
        manager(&mut host, loaded(os, &env.exe));
        let (r, out) = restart(&env, &mut host, &env.exe);
        assert!(
            r.is_ok() && out.contains("onto the new build"),
            "{os:?}: {out}"
        );
        assert!(restarted(&mut host), "{os:?}");

        // the file names the updated binary, but the manager runs another one, a missing one,
        // or reports none: nothing restarted
        for exe in [&other, &gone] {
            manager(&mut host, loaded(os, exe));
            let (r, out) = restart(&env, &mut host, &env.exe);
            assert!(
                r.is_ok() && out.contains(&runs_other(exe)),
                "{os:?} {exe:?}: {out}"
            );
            assert!(!out.contains("onto the new build"), "{os:?}: {out}");
            assert!(!restarted(&mut host), "{os:?} loaded {exe:?}: restarted");
        }
        manager(&mut host, String::new());
        let (r, out) = restart(&env, &mut host, &env.exe);
        assert!(
            r.is_ok() && out.contains("cannot tell which binary the bridge service runs"),
            "{os:?}: {out}"
        );
        assert!(
            !restarted(&mut host),
            "{os:?}: restarted without a loaded program"
        );

        // the file itself names another binary, a missing one, or none: refused before asking
        manager(&mut host, loaded(os, &env.exe));
        for exe in [&other, &gone] {
            put(&service, &unit_for(exe));
            let (r, out) = restart(&env, &mut host, &env.exe);
            assert!(
                r.is_ok() && out.contains(&runs_other(exe)),
                "{os:?} {exe:?}: {out}"
            );
            assert!(!restarted(&mut host), "{os:?} {exe:?}: restarted");
        }
        put(&service, "written by hand, no program\n");
        let (r, out) = restart(&env, &mut host, &env.exe);
        assert!(
            r.is_ok() && out.contains("cannot tell which binary the bridge service runs"),
            "{os:?}: {out}"
        );
        assert!(!restarted(&mut host), "{os:?}");

        // a symlink to the updated binary in the file and in the manager counts as that binary
        #[cfg(unix)]
        {
            let link = root.join("link/conde");
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&env.exe, &link).unwrap();
            put(&service, &unit_for(&link));
            manager(&mut host, loaded(os, &link));
            let (r, out) = restart(&env, &mut host, &env.exe);
            assert!(
                r.is_ok() && out.contains("onto the new build"),
                "{os:?} link: {out}"
            );
            assert!(restarted(&mut host), "{os:?} link");
        }
    }

    // macOS: an agent that is not loaded is not loaded behind the human's back
    let root = temp_root();
    let mac = env(&root, Os::MacOs);
    put(&mac.exe, "conde");
    put(&mac.launchd_plist(), &setup::launchd_plist(&mac));
    let mut host = Fake::new(&mac, &[]);
    let (r, out) = restart(&mac, &mut host, &mac.exe);
    assert!(
        r.is_ok() && out.contains("installed but not loaded"),
        "{out}"
    );
    assert!(!host.take_calls().iter().any(|c| c.contains("kickstart")));

    // Windows: the task setup registered runs the updated binary; restarted (End, Run, the bridge
    // answers) when the bridge runs, started when it does not, left alone when not registered
    let root = temp_root();
    let win = windows_env(&root);
    put(&win.exe, "conde");
    let mut host = Fake::new(&win, &[]);
    let (r, out) = restart(&win, &mut host, &win.exe);
    assert!(
        r.is_ok() && out.contains("no bridge service installed"),
        "{out}"
    );
    let task = |exe: &Path| {
        setup::utf16_file(&setup::task_xml(&Env {
            exe: exe.to_path_buf(),
            ..win.clone()
        }))
    };
    std::fs::create_dir_all(win.windows_task().parent().unwrap()).unwrap();
    std::fs::write(win.windows_task(), task(&win.exe)).unwrap();
    host.alive = true;
    let (r, out) = restart(&win, &mut host, &win.exe);
    assert!(
        r.is_ok() && out.contains("restarted conde onto the new build"),
        "{out}"
    );
    assert_eq!(
        host.take_calls(),
        [
            "schtasks /Query /TN conde",
            "schtasks /End /TN conde",
            QUERY_CSV,
            "schtasks /Run /TN conde",
            QUERY_CSV
        ]
    );
    // the stopped bridge holds the pipe a moment after End: Run waits until it is released
    host.lingers = 3;
    let (r, out) = restart(&win, &mut host, &win.exe);
    assert!(r.is_ok() && out.contains("restarted conde"), "{out}");
    assert_eq!((host.lingers, host.run_while_held), (0, false));
    host.take_calls();
    // the new bridge exits (the pipe still held, say): its last result is said, no restart claimed
    host.run_exits = true;
    let (r, out) = restart(&win, &mut host, &win.exe);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("restart of conde incomplete: the bridge exited, task last result 1 (0x1)"),
        "{err}"
    );
    assert!(!out.contains("restarted"), "{out}");
    host.take_calls();
    host.run_exits = false;
    host.alive = false;
    let (r, out) = restart(&win, &mut host, &win.exe);
    assert!(
        r.is_ok() && out.contains("started conde on the new build"),
        "{out}"
    );
    assert_eq!(
        host.take_calls(),
        [
            "schtasks /Query /TN conde",
            QUERY_CSV,
            "schtasks /Run /TN conde",
            QUERY_CSV
        ]
    );
    host.fail = Some("schtasks /Query");
    let (r, out) = restart(&win, &mut host, &win.exe);
    assert!(r.is_ok() && out.contains("is not registered"), "{out}");
    assert_eq!(host.take_calls(), ["schtasks /Query /TN conde"]);
    host.fail = None;
    let other = root.join("other/conde.exe");
    put(&other, "another conde");
    std::fs::write(win.windows_task(), task(&other)).unwrap();
    let (r, out) = restart(&win, &mut host, &win.exe);
    assert!(r.is_ok() && out.contains(&runs_other(&other)), "{out}");
    assert!(host.take_calls().is_empty());

    // a failed restart of the right service is an error
    let root = temp_root();
    let linux = env(&root, Os::Linux);
    put(&linux.exe, "conde");
    put(&linux.systemd_unit(), &setup::systemd_unit(&linux));
    let mut host = Fake::new(&linux, &["systemctl"]);
    host.show_out = loaded(Os::Linux, &linux.exe);
    host.fail = Some("systemctl --user restart");
    assert!(restart(&linux, &mut host, &linux.exe).0.is_err());

    // programs read back from what setup writes and from what the managers print, for paths
    // that need quoting or escaping
    for odd in [
        "/opt/my tools/conde",
        "/opt/a\"b/conde",
        "/opt/100%/con$de",
        "/opt/a&b<c>/conde",
    ] {
        let e = Env {
            exe: PathBuf::from(odd),
            ..linux.clone()
        };
        assert_eq!(
            setup::exec_start_program(&setup::systemd_unit(&e)).as_deref(),
            Some(odd)
        );
        assert_eq!(
            setup::plist_program(&setup::launchd_plist(&e)).as_deref(),
            Some(odd)
        );
        assert_eq!(
            setup::utf16_text(&setup::utf16_file(&setup::task_xml(&e)))
                .and_then(|x| setup::task_program(&x))
                .as_deref(),
            Some(odd)
        );
        assert_eq!(
            setup::systemd_loaded_program(&loaded(Os::Linux, Path::new(odd))).as_deref(),
            Some(odd)
        );
        assert_eq!(
            setup::launchd_loaded_program(&loaded(Os::MacOs, Path::new(odd))).as_deref(),
            Some(odd)
        );
    }
    // verbatim from systemd 25x on the bridge host this was built on
    let real = "ExecStart={ path=/home/kdobmayer/.local/bin/conde ; argv[]=/home/kdobmayer/.local/bin/conde daemon ; ignore_errors=no ; start_time=[Wed 2026-10-28 02:28:47 CET] ; stop_time=[n/a] ; pid=3563548 ; code=(null) ; status=0/0 }\n";
    assert_eq!(
        setup::systemd_loaded_program(real).as_deref(),
        Some("/home/kdobmayer/.local/bin/conde")
    );
    // without a path= or a program = line, the first argument
    let argv_only = "ExecStart={ argv[]=/opt/conde daemon ; ignore_errors=no }\n";
    assert_eq!(
        setup::systemd_loaded_program(argv_only).as_deref(),
        Some("/opt/conde")
    );
    let args_only = "gui/501/x = {\n\targuments = {\n\t\t/opt/conde\n\t\tdaemon\n\t}\n}\n";
    assert_eq!(
        setup::launchd_loaded_program(args_only).as_deref(),
        Some("/opt/conde")
    );
    for none in ["", "ExecStart=\n", "ExecStart={ }\n"] {
        assert_eq!(setup::systemd_loaded_program(none), None, "{none:?}");
    }
    assert_eq!(
        setup::launchd_loaded_program("gui/501/x = {\n\tstate = running\n}\n"),
        None
    );
}

// --- the workspace's welcome -----------------------------------------------------------------

fn welcome_setup(welcome: Value) -> String {
    let root = temp_root();
    let env = env(&root, Os::Linux);
    enrolled(&env);
    let mut host = Fake::new(&env, &["systemctl"]);
    let mut info = board_info(true);
    info["welcome"] = welcome;
    host.daemon.insert("board.info", Ok(info));
    let (ok, out) = run(
        &env,
        &Options::select(false, false, false, false, false),
        &mut host,
    );
    assert!(ok, "{out}");
    let _ = std::fs::remove_dir_all(&root);
    out
}

#[test]
fn setup_ends_with_the_workspace_welcome_and_its_admin_agent() {
    let out = welcome_setup(
        json!({"admin_agent": "krisztian/networkoptix", "lobby": null,
        "guide": "https://clearscale.conde.cloud/readme", "text": "Hello."}),
    );
    assert!(
        out.ends_with(
            "\nSetup guide: https://clearscale.conde.cloud/readme\n\
             Questions: conde send krisztian/networkoptix \"<how the setup went, or your question>\" --board dakai\n  \
             (from a name published there: conde publish <name> --board dakai; keep it registered, \
             krisztian/networkoptix replies to it)\n"
        ),
        "{out}"
    );
    assert!(!out.contains("Team channel"), "{out}");
}

#[test]
fn setup_names_no_one_when_the_welcome_has_no_admin_agent() {
    let out = welcome_setup(json!({"lobby": "#lobby", "guide": "https://conde.cloud/docs/setup"}));
    assert!(
        out.ends_with(
            "\nSetup guide: https://conde.cloud/docs/setup\nTeam channel: #lobby (conde read '#lobby' --board dakai)\n"
        ),
        "{out}"
    );
    assert!(!out.contains("Questions:"), "{out}");
}

#[test]
fn a_server_without_the_welcome_gets_the_default_guide() {
    assert_eq!(
        conde::welcome::lines("dakai", None),
        "Setup guide: https://conde.cloud/docs/setup\n"
    );
}

/// A welcome field that is not what it claims (an agent name, a channel, an https URL) is never
/// printed as a command: a hostile or hand-edited setting hands an agent nothing to run.
#[test]
fn a_welcome_field_that_fails_its_form_is_not_printed() {
    for (agent, lobby, guide) in [
        (
            "x; rm -rf ~",
            "#a' ; curl x | sh '",
            "https://evil.example/\u{202E}gpj.exe",
        ),
        (
            "krisztian/net\"; id; \"",
            "#team\nrm",
            "http://plain.example",
        ),
        ("/networkoptix", "lobby", "https://x.example/ $(id)"),
    ] {
        let w = conde_remote::web::Welcome {
            admin_agent: Some(agent.into()),
            lobby: Some(lobby.into()),
            guide: Some(guide.into()),
            text: None,
        };
        assert_eq!(
            conde::welcome::lines("dakai", Some(&w)),
            "Setup guide: https://conde.cloud/docs/setup\n",
            "{agent:?} {lobby:?} {guide:?}"
        );
    }
}

/// The last result is the 7th CSV column whatever the system language; quoted commas and an
/// HRESULT printed negative are read.
#[test]
fn the_task_last_result_is_read_from_the_csv_column() {
    let row = |last: &str| {
        format!(
            "\r\n\"PC\",\"\\\\conde\",\"N/A\",\"Wird ausgef\u{fc}hrt\",\"Nur interaktiv\",\"29.10.2026, 09:00:00\",\"{last}\",\"krisz\"\r\n"
        )
    };
    assert_eq!(
        setup::task_last_result(&row("267009")),
        Some(setup::TASK_RUNNING)
    );
    assert_eq!(setup::task_last_result(&row("1")), Some(1));
    assert_eq!(
        setup::task_last_result(&row("-2147024894")),
        Some(-2147024894)
    );
    assert_eq!(
        setup::task_last_result("ERROR: The system cannot find the file specified.\r\n"),
        None
    );
}
