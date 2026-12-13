//! Client-side identity: which harness address is this shell?
//!
//! From kond, made symmetric: `CODEX_THREAD_ID` is authoritative unless the
//! nearest harness process above us is Claude; `CLAUDE_CODE_SESSION_ID` unless
//! it is Codex (a Codex child never inherits its parent Claude session);
//! `ANTIGRAVITY_ROOT_CONVERSATION_ID` when it is `agy`, which in turn never takes another
//! harness's marker; `human:<USER>` only when a successful walk of the process ancestry found no
//! harness at all (a marker-less shell under an agent, or one whose ancestry
//! cannot be read, must never act as the human).

use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Codex,
    Antigravity,
}

impl Harness {
    fn as_str(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Antigravity => "antigravity",
        }
    }

    /// A program name or path: `claude`, `codex` or `agy` (npm's native `claude.exe` too), an
    /// unrenamed Codex release binary, or Claude Code's native install, a binary named after
    /// its version in `claude/versions/`.
    fn from_program(name: &str) -> Option<Harness> {
        let mut parts = name.rsplit('/');
        let base = parts.next().unwrap_or(name);
        match base.strip_suffix(".exe").unwrap_or(base) {
            "claude" => Some(Harness::Claude),
            "codex" => Some(Harness::Codex),
            "agy" => Some(Harness::Antigravity),
            stem if is_codex_release(stem) => Some(Harness::Codex),
            _ => (!base.is_empty()
                && parts.next() == Some("versions")
                && parts.next() == Some("claude"))
            .then_some(Harness::Claude),
        }
    }

    /// The harness whose npm package a path lies in, either separator, any case.
    fn from_npm_path(path: &str) -> Option<Harness> {
        let path = path.to_lowercase().replace('\\', "/");
        [
            ("/@anthropic-ai/claude-code/", Harness::Claude),
            ("/@anthropic-ai/claude-agent-sdk/", Harness::Claude),
            ("/@openai/codex/", Harness::Codex),
        ]
        .into_iter()
        .find_map(|(package, h)| path.contains(package).then_some(h))
    }
}

/// A Codex GitHub release asset as downloaded: `codex-<arch>-<target>`, e.g.
/// `codex-x86_64-unknown-linux-musl` (comm truncates it, so exe or argv0 decides).
fn is_codex_release(stem: &str) -> bool {
    let Some(triple) = stem.strip_prefix("codex-") else {
        return false;
    };
    [
        "-unknown-linux-musl",
        "-unknown-linux-gnu",
        "-apple-darwin",
        "-pc-windows-msvc",
    ]
    .into_iter()
    .any(|target| {
        triple
            .strip_suffix(target)
            .is_some_and(|arch| !arch.is_empty() && !arch.contains('-'))
    })
}

/// `node`, `nodejs`, `bun` or `bunx`, by name or path, `.exe` on any OS (npm's bun ships
/// `bin/bun.exe` on Linux too): a process whose script decides what it is.
fn is_script_host(name: &str) -> bool {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    matches!(
        base.strip_suffix(".exe").unwrap_or(base),
        "node" | "nodejs" | "bun" | "bunx"
    )
}

/// argv0, the given program names, and for a script host the harness its script is: an
/// npm package path in an argument, or a script named `claude`/`codex` (an npm bin link
/// run through its `#!/usr/bin/env node` shebang).
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn unix_names(argv: &[String], others: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut names: Vec<String> = argv
        .first()
        .filter(|a| !a.is_empty())
        .cloned()
        .into_iter()
        .collect();
    names.extend(others.into_iter().filter(|n| !n.is_empty()));
    if names.iter().any(|n| is_script_host(n)) {
        let script = argv.iter().skip(1).find(|a| !a.starts_with('-'));
        if let Some(h) = argv
            .iter()
            .skip(1)
            .find_map(|a| Harness::from_npm_path(a))
            .or_else(|| script.and_then(|s| Harness::from_program(s)))
        {
            names.push(h.as_str().to_string());
        }
    }
    names
}

/// What the walk up the process tree found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ancestry {
    /// The nearest harness process above us.
    Harness(Harness),
    /// The walk reached the root without meeting a harness.
    NoHarness,
    /// The walk failed, or this OS has no supported process table.
    Unknown,
}

/// For callers that only know an optional harness: no harness known means
/// the ancestry is unknown, never "no harness".
impl From<Option<Harness>> for Ancestry {
    fn from(h: Option<Harness>) -> Ancestry {
        h.map_or(Ancestry::Unknown, Ancestry::Harness)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum IdentityError {
    #[error(
        "cannot determine identity: no session markers, but this process runs under a {0} agent; \
         refusing to act as the human. Use conde from the agent's own shell"
    )]
    UnderHarness(&'static str),
    #[error(
        "cannot determine identity: CLAUDE_CODE_SESSION_ID is set, but the nearest agent harness is {0}, \
         so the marker is inherited; refusing to act as that Claude session"
    )]
    InheritedClaudeMarker(&'static str),
    #[error(
        "cannot determine identity: the markers of an Antigravity conversation and of another agent session are \
         both set, and no agent process above this one says which it is; refusing to guess"
    )]
    AmbiguousMarkers,
    #[error(
        "cannot determine identity: no session markers, and cannot determine the process ancestry; \
         refusing to act as the human"
    )]
    UnknownAncestry,
    #[error(
        "cannot determine identity: no CLAUDE_CODE_SESSION_ID / CODEX_THREAD_ID / ANTIGRAVITY_CONVERSATION_ID / USER in environment"
    )]
    NoMarkers,
}

/// The identity-relevant environment of a shell.
#[derive(Clone, Debug, Default)]
pub struct Markers {
    pub codex_thread: Option<String>,
    pub claude_session: Option<String>,
    /// The root conversation of an Antigravity shell: its subagents act as the conversation.
    pub antigravity: Option<String>,
    pub user: Option<String>,
}

impl Markers {
    pub fn from_env() -> Markers {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Markers {
            codex_thread: var("CODEX_THREAD_ID"),
            claude_session: var("CLAUDE_CODE_SESSION_ID"),
            antigravity: var("ANTIGRAVITY_ROOT_CONVERSATION_ID")
                .or_else(|| var("ANTIGRAVITY_CONVERSATION_ID")),
            user: var(crate::util::USER_VAR),
        }
    }
}

/// Derive `kind:target` (no host; the server stamps it). `ancestry` is asked
/// at most once. Unknown ancestry never overrides a session marker; it only
/// blocks the human fallback.
pub fn derive_address<A: Into<Ancestry>>(
    m: &Markers,
    ancestry: impl FnOnce() -> A,
) -> Result<String, IdentityError> {
    let mut ancestry = Some(ancestry);
    let mut cached: Option<Ancestry> = None;
    let mut ancestor =
        || *cached.get_or_insert_with(|| ancestry.take().map_or(Ancestry::Unknown, |f| f().into()));
    if let Some(conversation) = &m.antigravity {
        match ancestor() {
            Ancestry::Harness(Harness::Antigravity) => {
                return Ok(format!("antigravity:{conversation}"));
            }
            // a Claude or Codex session started from an Antigravity shell inherits the marker
            Ancestry::Harness(_) => {}
            Ancestry::NoHarness | Ancestry::Unknown => {
                return match (&m.codex_thread, &m.claude_session) {
                    (None, None) => Ok(format!("antigravity:{conversation}")),
                    _ => Err(IdentityError::AmbiguousMarkers),
                };
            }
        }
    }
    if let Some(thread) = &m.codex_thread
        && !matches!(
            ancestor(),
            Ancestry::Harness(Harness::Claude | Harness::Antigravity)
        )
    {
        return Ok(format!("codex:{thread}"));
    }
    if let Some(session) = &m.claude_session {
        return match ancestor() {
            Ancestry::Harness(h @ (Harness::Codex | Harness::Antigravity)) => {
                Err(IdentityError::InheritedClaudeMarker(h.as_str()))
            }
            _ => Ok(format!("claude:{session}")),
        };
    }
    if let Some(user) = &m.user {
        return match ancestor() {
            Ancestry::Harness(h) => Err(IdentityError::UnderHarness(h.as_str())),
            Ancestry::Unknown => Err(IdentityError::UnknownAncestry),
            Ancestry::NoHarness => Ok(format!("human:{}", user.to_lowercase())),
        };
    }
    Err(IdentityError::NoMarkers)
}

/// One process as the ancestry walk needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcEntry {
    pub ppid: u32,
    /// Program names to match (argv0, executable path, kernel comm).
    pub names: Vec<String>,
}

/// A source of process facts; injectable so every platform's walk is
/// testable anywhere.
pub trait ProcessTable {
    /// None when the process cannot be read.
    fn entry(&self, pid: u32) -> Option<ProcEntry>;
}

/// Walk from `start` up the parent chain to the nearest harness.
pub fn walk(table: &impl ProcessTable, start: u32) -> Ancestry {
    walk_to(table, start).0
}

/// [`walk`], and the pid it ended at: the harness's own when it found one.
fn walk_to(table: &impl ProcessTable, start: u32) -> (Ancestry, u32) {
    let mut pid = start;
    for _ in 0..64 {
        let Some(entry) = table.entry(pid) else {
            return (Ancestry::Unknown, pid);
        };
        if let Some(h) = entry.names.iter().find_map(|n| Harness::from_program(n)) {
            return (Ancestry::Harness(h), pid);
        }
        if entry.ppid <= 1 {
            return (Ancestry::NoHarness, pid);
        }
        pid = entry.ppid;
    }
    (Ancestry::Unknown, pid)
}

/// This process's ancestry, read from the OS process table.
pub fn harness_ancestor() -> Ancestry {
    ancestor().0
}

/// The pid of the Antigravity process this one runs under, when that is the nearest harness.
pub fn antigravity_pid() -> Option<u32> {
    match ancestor() {
        (Ancestry::Harness(Harness::Antigravity), pid) => Some(pid),
        _ => None,
    }
}

fn ancestor() -> (Ancestry, u32) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        walk_to(&SystemTable, std::process::id())
    }
    #[cfg(windows)]
    {
        match crate::win::process_snapshot() {
            Ok(rows) => walk_to(
                &WindowsTable {
                    rows,
                    created: conde_transport::win::process_created,
                    cmdline: crate::win::command_line,
                },
                std::process::id(),
            ),
            Err(_) => (Ancestry::Unknown, 0),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        (Ancestry::Unknown, 0)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct SystemTable;

// --- Linux: /proc ------------------------------------------------------------

#[cfg(target_os = "linux")]
impl ProcessTable for SystemTable {
    fn entry(&self, pid: u32) -> Option<ProcEntry> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok();
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        linux_entry(
            &stat,
            cmdline.as_deref(),
            exe.as_deref().map(|p| p.to_string_lossy()).as_deref(),
        )
    }
}

/// `/proc/<pid>/stat` (comm, ppid), argv from `/proc/<pid>/cmdline` and the
/// `/proc/<pid>/exe` target, which names a binary an update replaced `... (deleted)`.
#[cfg(any(target_os = "linux", test))]
fn linux_entry(stat: &str, cmdline: Option<&[u8]>, exe: Option<&str>) -> Option<ProcEntry> {
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    let comm = stat.get(open + 1..close)?.to_string();
    let ppid = stat
        .get(close + 2..)?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    let argv: Vec<String> = cmdline
        .map(|raw| {
            raw.strip_suffix(&[0])
                .unwrap_or(raw)
                .split(|b| *b == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect()
        })
        .unwrap_or_default();
    let exe = exe.map(|e| e.strip_suffix(" (deleted)").unwrap_or(e).to_string());
    Some(ProcEntry {
        ppid,
        names: unix_names(&argv, exe.into_iter().chain([comm])),
    })
}

// --- Windows: a Toolhelp snapshot --------------------------------------------

/// A Windows process table: one snapshot (pid -> parent pid, image file name), with
/// creation times and command lines read for the processes the walk visits.
#[cfg(any(windows, test))]
pub struct WindowsTable<C, L> {
    pub rows: std::collections::HashMap<u32, (u32, String)>,
    /// Creation time (FILETIME) of a live process.
    pub created: C,
    pub cmdline: L,
}

#[cfg(any(windows, test))]
impl<C: Fn(u32) -> Option<u64>, L: Fn(u32) -> Option<String>> ProcessTable for WindowsTable<C, L> {
    fn entry(&self, pid: u32) -> Option<ProcEntry> {
        let (ppid, image) = self.rows.get(&pid)?;
        // Windows keeps the pid of a parent that exited, and may reuse it: a parent that is
        // gone, or younger than its child, makes the child a root of the walk.
        let parent = self.rows.contains_key(ppid)
            && match ((self.created)(*ppid), (self.created)(pid)) {
                (Some(p), Some(c)) => p <= c,
                _ => true,
            };
        Some(windows_entry(
            if parent { *ppid } else { 0 },
            image,
            (self.cmdline)(pid).as_deref(),
        ))
    }
}

/// A file name without directories or a `.exe` suffix, lowercased (`claude`).
#[cfg(any(windows, test))]
fn windows_program(path: &str) -> String {
    let base = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_lowercase();
    base.strip_suffix(".exe")
        .map(str::to_string)
        .unwrap_or(base)
}

/// The first word of a command line, quoted or not.
#[cfg(any(windows, test))]
fn windows_argv0(cmdline: &str) -> Option<&str> {
    let line = cmdline.trim_start();
    let word = match line.strip_prefix('"') {
        Some(rest) => rest.split('"').next(),
        None => line.split_whitespace().next(),
    };
    word.filter(|w| !w.is_empty())
}

/// A Windows process: its image name, argv0 from the command line, and for a script
/// host (`node`, `bun`) the harness whose npm package the command line runs, since an
/// npm-installed Claude Code is `node.exe ...\@anthropic-ai\claude-code\cli.js`.
#[cfg(any(windows, test))]
fn windows_entry(ppid: u32, image: &str, cmdline: Option<&str>) -> ProcEntry {
    let mut names = vec![windows_program(image)];
    if let Some(line) = cmdline {
        if let Some(argv0) = windows_argv0(line)
            .map(windows_program)
            .filter(|a| !names.contains(a))
        {
            names.push(argv0);
        }
        if names.iter().any(|n| is_script_host(n))
            && let Some(h) = Harness::from_npm_path(line)
        {
            names.push(h.as_str().to_string());
        }
    }
    ProcEntry { ppid, names }
}

// --- macOS: libproc ----------------------------------------------------------

#[cfg(target_os = "macos")]
impl ProcessTable for SystemTable {
    fn entry(&self, pid: u32) -> Option<ProcEntry> {
        use std::ffi::c_void;
        let pid = libc::c_int::try_from(pid).ok()?;
        // PROC_PIDT_SHORTBSDINFO needs no privilege over the target, unlike
        // PROC_PIDTBSDINFO, so root-owned ancestors (login) stay readable.
        let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                (&raw mut info).cast::<c_void>(),
                size,
            )
        };
        if got != size {
            return None;
        }
        let comm: Vec<u8> = info.pbsi_comm.iter().map(|c| *c as u8).collect();

        let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let n = unsafe {
            libc::proc_pidpath(pid, path.as_mut_ptr().cast::<c_void>(), path.len() as u32)
        };
        let path = (n > 0).then(|| String::from_utf8_lossy(&path[..n as usize]).into_owned());

        // argv0 (KERN_PROCARGS2) names a harness started through a symlink
        // to a versioned binary; it is readable for our own user's processes,
        // which is where a harness lives.
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut len: libc::size_t = 0;
        let mut args = Vec::new();
        let sized = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if sized == 0 && len > 0 {
            args.resize(len, 0);
            let ok = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    args.as_mut_ptr().cast::<c_void>(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            args.truncate(if ok == 0 { len } else { 0 });
        }
        Some(darwin_entry(info.pbsi_ppid, &comm, path.as_deref(), &args))
    }
}

/// A macOS process from `proc_bsdshortinfo` (ppid, comm truncated to
/// MAXCOMLEN), `proc_pidpath` and the raw `KERN_PROCARGS2` buffer.
#[cfg(any(target_os = "macos", test))]
fn darwin_entry(ppid: u32, comm: &[u8], path: Option<&str>, procargs2: &[u8]) -> ProcEntry {
    let comm = comm.split(|b| *b == 0).next().unwrap_or_default();
    let others = [
        path.map(str::to_string),
        Some(String::from_utf8_lossy(comm).into_owned()),
    ];
    ProcEntry {
        ppid,
        names: unix_names(&darwin_argv(procargs2), others.into_iter().flatten()),
    }
}

/// argv from a `KERN_PROCARGS2` buffer: argc (native i32), the exec path,
/// NUL padding, then argv, then the environment.
#[cfg(any(target_os = "macos", test))]
fn darwin_argv(buf: &[u8]) -> Vec<String> {
    let parse = || {
        let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
        let rest = &buf[4..];
        let after = &rest[rest.iter().position(|b| *b == 0)?..];
        let start = after.iter().position(|b| *b != 0)?;
        Some(
            after[start..]
                .split(|b| *b == 0)
                .take(usize::try_from(argc).unwrap_or(0))
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect(),
        )
    };
    parse().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn markers(codex: Option<&str>, claude: Option<&str>, user: Option<&str>) -> Markers {
        Markers {
            codex_thread: codex.map(Into::into),
            claude_session: claude.map(Into::into),
            antigravity: None,
            user: user.map(Into::into),
        }
    }

    const CLAUDE: Ancestry = Ancestry::Harness(Harness::Claude);
    const CODEX: Ancestry = Ancestry::Harness(Harness::Codex);
    const AGY: Ancestry = Ancestry::Harness(Harness::Antigravity);

    #[test]
    fn an_antigravity_shell_is_its_conversation_whatever_it_inherited() {
        let mut m = markers(Some("t1"), Some("s1"), Some("me"));
        m.antigravity = Some("c1".into());
        assert_eq!(derive_address(&m, || AGY).unwrap(), "antigravity:c1");
        // a session started from that shell keeps its own identity
        assert_eq!(derive_address(&m, || CLAUDE).unwrap(), "claude:s1");
        assert_eq!(derive_address(&m, || CODEX).unwrap(), "codex:t1");
        for unseen in [Ancestry::Unknown, Ancestry::NoHarness] {
            assert_eq!(
                derive_address(&m, || unseen),
                Err(IdentityError::AmbiguousMarkers)
            );
            let alone = Markers {
                antigravity: Some("c1".into()),
                ..Markers::default()
            };
            assert_eq!(derive_address(&alone, || unseen).unwrap(), "antigravity:c1");
        }
    }

    #[test]
    fn under_agy_no_other_harness_marker_and_no_human_counts() {
        let refused = Err(IdentityError::UnderHarness("antigravity"));
        assert_eq!(
            derive_address(&markers(Some("t1"), None, Some("me")), || AGY),
            refused
        );
        assert_eq!(
            derive_address(&markers(None, None, Some("me")), || AGY),
            refused
        );
        assert_eq!(
            derive_address(&markers(None, Some("s1"), Some("me")), || AGY),
            Err(IdentityError::InheritedClaudeMarker("antigravity"))
        );
        let mut inherited = markers(None, None, Some("me"));
        inherited.antigravity = Some("c1".into());
        assert_eq!(
            derive_address(&inherited, || CLAUDE),
            Err(IdentityError::UnderHarness("claude"))
        );
    }

    #[test]
    fn the_walk_names_the_agy_process_it_ended_at() {
        let entry = |ppid, name: &str| ProcEntry {
            ppid,
            names: vec![name.to_string()],
        };
        let table = Fake(HashMap::from([
            (9, entry(8, "conde")),
            (8, entry(7, "/bin/bash")),
            (7, entry(5, "/home/me/.local/bin/agy")),
            (5, entry(1, "claude")),
        ]));
        assert_eq!(walk_to(&table, 9), (AGY, 7));
    }

    #[test]
    fn codex_is_authoritative_outside_claude() {
        let m = markers(Some("t1"), Some("s1"), Some("me"));
        assert_eq!(derive_address(&m, || CODEX).unwrap(), "codex:t1");
        assert_eq!(
            derive_address(&m, || Ancestry::NoHarness).unwrap(),
            "codex:t1"
        );
        assert_eq!(
            derive_address(&m, || Ancestry::Unknown).unwrap(),
            "codex:t1"
        );
    }

    #[test]
    fn nearest_claude_owns_mixed_markers() {
        let m = markers(Some("t1"), Some("s1"), Some("me"));
        assert_eq!(derive_address(&m, || CLAUDE).unwrap(), "claude:s1");
    }

    #[test]
    fn claude_with_only_inherited_codex_never_becomes_human() {
        let m = markers(Some("t1"), None, Some("me"));
        assert_eq!(
            derive_address(&m, || CLAUDE),
            Err(IdentityError::UnderHarness("claude"))
        );
    }

    #[test]
    fn markerless_shell_under_harness_refuses_human() {
        let m = markers(None, None, Some("me"));
        assert_eq!(
            derive_address(&m, || CODEX),
            Err(IdentityError::UnderHarness("codex"))
        );
        assert_eq!(
            derive_address(&m, || Ancestry::NoHarness).unwrap(),
            "human:me"
        );
        assert_eq!(
            derive_address(&markers(None, None, None), || Ancestry::NoHarness),
            Err(IdentityError::NoMarkers)
        );
    }

    #[test]
    fn unknown_ancestry_refuses_the_human() {
        let m = markers(None, None, Some("me"));
        let err = derive_address(&m, || Ancestry::Unknown).unwrap_err();
        assert_eq!(err, IdentityError::UnknownAncestry);
        assert!(
            err.to_string()
                .contains("cannot determine the process ancestry; refusing to act as the human")
        );
        // an Option-only caller with no harness known is Unknown, not "no harness"
        assert_eq!(
            derive_address(&m, || None::<Harness>),
            Err(IdentityError::UnknownAncestry)
        );
    }

    #[test]
    fn claude_marker_counts_unless_the_nearest_harness_is_codex() {
        let m = markers(None, Some("s1"), Some("me"));
        assert_eq!(derive_address(&m, || CLAUDE).unwrap(), "claude:s1");
        assert_eq!(
            derive_address(&m, || Ancestry::NoHarness).unwrap(),
            "claude:s1"
        );
        assert_eq!(
            derive_address(&m, || Ancestry::Unknown).unwrap(),
            "claude:s1"
        );
    }

    #[test]
    fn codex_child_never_inherits_the_parent_claude_identity() {
        let m = markers(None, Some("parent"), Some("me"));
        assert_eq!(
            derive_address(&m, || CODEX),
            Err(IdentityError::InheritedClaudeMarker("codex"))
        );
    }

    struct Fake(HashMap<u32, ProcEntry>);

    impl ProcessTable for Fake {
        fn entry(&self, pid: u32) -> Option<ProcEntry> {
            self.0.get(&pid).cloned()
        }
    }

    fn procargs2(exec: &str, argv: &[&str]) -> Vec<u8> {
        let mut buf = (argv.len() as i32).to_ne_bytes().to_vec();
        buf.extend_from_slice(exec.as_bytes());
        buf.extend_from_slice(&[0, 0, 0, 0]);
        for a in argv {
            buf.extend_from_slice(a.as_bytes());
            buf.push(0);
        }
        buf
    }

    /// A macOS-shaped table: comm bytes as the kernel keeps them (16, NUL
    /// padded), executable paths, raw KERN_PROCARGS2 buffers.
    /// (pid, ppid, comm, executable path, KERN_PROCARGS2 buffer)
    type DarwinProc<'a> = (u32, u32, &'a str, Option<&'a str>, Vec<u8>);

    fn darwin_table(procs: &[DarwinProc]) -> Fake {
        Fake(
            procs
                .iter()
                .map(|(pid, ppid, comm, path, args)| {
                    let mut c = [0u8; 16];
                    let n = comm.len().min(16);
                    c[..n].copy_from_slice(&comm.as_bytes()[..n]);
                    (*pid, darwin_entry(*ppid, &c, *path, args))
                })
                .collect(),
        )
    }

    #[test]
    fn darwin_walk_finds_harness_by_comm_path_or_argv0() {
        // conde <- zsh <- codex (comm) <- launchd
        let t = darwin_table(&[
            (500, 400, "conde", Some("/opt/homebrew/bin/conde"), vec![]),
            (400, 300, "zsh", Some("/bin/zsh"), vec![]),
            (300, 1, "codex", Some("/opt/homebrew/bin/codex"), vec![]),
        ]);
        assert_eq!(walk(&t, 500), CODEX);
        // claude installed as a versioned binary behind a symlink: comm and
        // path name the version, argv0 names the harness
        let t = darwin_table(&[
            (500, 300, "conde", None, vec![]),
            (
                300,
                1,
                "2.1.77",
                Some("/Users/k/.local/share/claude/versions/2.1.77"),
                procargs2(
                    "/Users/k/.local/share/claude/versions/2.1.77",
                    &["claude", "--resume"],
                ),
            ),
        ]);
        assert_eq!(walk(&t, 500), CLAUDE);
        // comm truncated to 16 chars: the full path still decides
        let t = darwin_table(&[(
            500,
            1,
            "a-very-long-name-xx",
            Some("/usr/local/bin/codex"),
            vec![],
        )]);
        assert_eq!(walk(&t, 500), CODEX);
    }

    #[test]
    fn darwin_walk_without_harness_and_on_failure() {
        // Terminal -> login (root, no argv readable) -> zsh -> conde
        let t = darwin_table(&[
            (500, 400, "conde", None, vec![]),
            (
                400,
                350,
                "zsh",
                Some("/bin/zsh"),
                procargs2("/bin/zsh", &["-zsh"]),
            ),
            (350, 1, "login", Some("/usr/bin/login"), vec![]),
        ]);
        assert_eq!(walk(&t, 500), Ancestry::NoHarness);
        // an unreadable ancestor makes the ancestry unknown, never "no harness"
        let t = darwin_table(&[(500, 400, "conde", None, vec![])]);
        assert_eq!(walk(&t, 500), Ancestry::Unknown);
    }

    #[test]
    fn darwin_argv_parsing() {
        assert_eq!(
            darwin_argv(&procargs2("/x/y", &["codex", "exec"])),
            ["codex", "exec"]
        );
        assert!(darwin_argv(&procargs2("/x/y", &[])).is_empty());
        assert!(darwin_argv(&[1, 0]).is_empty());
        assert!(darwin_argv(&[]).is_empty());
    }

    #[test]
    fn linux_entries_from_proc_files() {
        let e = linux_entry(
            "123 (my (odd) comm) S 77 1 1 0",
            Some(b"/home/k/.local/bin/claude\0--x\0"),
            None,
        )
        .unwrap();
        assert_eq!(e.ppid, 77);
        assert_eq!(e.names, ["/home/k/.local/bin/claude", "my (odd) comm"]);
        assert_eq!(linux_entry("garbage", None, None), None);
        let t = Fake(HashMap::from([
            (9, linux_entry("9 (conde) S 8", None, None).unwrap()),
            (
                8,
                linux_entry("8 (bash) S 1", Some(b"-bash\0"), None).unwrap(),
            ),
        ]));
        assert_eq!(walk(&t, 9), Ancestry::NoHarness);
    }

    const NATIVE: &str = "/home/u/.local/share/claude/versions/2.1.312";

    fn linux_harness(stat: &str, cmdline: Option<&[u8]>, exe: Option<&str>) -> Ancestry {
        let e = linux_entry(stat, cmdline, exe).unwrap();
        let pid = stat.split_whitespace().next().unwrap().parse().unwrap();
        walk(&Fake(HashMap::from([(pid, e)])), pid)
    }

    #[test]
    fn linux_native_claude_by_exe_after_an_update_deleted_it() {
        // the reported shell: bash <- 2.1.312 <- 2.1.312 <- init, argv unreadable
        let deleted = format!("{NATIVE} (deleted)");
        let t = Fake(HashMap::from([
            (
                3829759,
                linux_entry(
                    "3829759 (bash) S 3526",
                    Some(b"/usr/bin/bash\0"),
                    Some("/usr/bin/bash"),
                )
                .unwrap(),
            ),
            (
                3526,
                linux_entry("3526 (2.1.312) S 3514", None, Some(&deleted)).unwrap(),
            ),
            (
                3514,
                linux_entry("3514 (2.1.312) S 1", None, Some(&deleted)).unwrap(),
            ),
        ]));
        assert_eq!(walk(&t, 3829759), CLAUDE);
    }

    #[test]
    fn linux_native_claude_by_versioned_argv0() {
        // exec'd by its versioned path: comm and argv0 name the version
        let argv = format!("{NATIVE}\0--resume\0");
        assert_eq!(
            linux_harness("3526 (2.1.312) S 1", Some(argv.as_bytes()), None),
            CLAUDE
        );
    }

    #[test]
    fn linux_npm_native_claude_exe() {
        // npm's Claude Code is a native bin/claude.exe, also on Linux
        let exe = "/usr/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe";
        assert_eq!(
            linux_harness("40 (claude.exe) S 1", Some(b"claude.exe\0"), Some(exe)),
            CLAUDE
        );
    }

    #[test]
    fn linux_script_host_claude() {
        let argv = b"node\0/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js\0--resume\0";
        assert_eq!(
            linux_harness("40 (node) S 1", Some(argv), Some("/usr/bin/node")),
            CLAUDE
        );
        let argv = b"/home/k/.bun/bin/bun\0/home/k/.bun/install/global/node_modules/@anthropic-ai/claude-code/cli.js\0";
        assert_eq!(linux_harness("40 (bun) S 1", Some(argv), None), CLAUDE);
    }

    #[test]
    fn linux_script_host_codex() {
        let argv = b"node\0/home/k/.nvm/versions/node/v22.20.0/lib/node_modules/@openai/codex/bin/codex.js\0exec\0";
        assert_eq!(linux_harness("40 (node) S 1", Some(argv), None), CODEX);
        // the npm bin link run through its `#!/usr/bin/env node` shebang
        let argv = b"node\0/home/k/.nvm/versions/node/v22.20.0/bin/codex\0";
        assert_eq!(linux_harness("40 (node) S 1", Some(argv), None), CODEX);
    }

    #[test]
    fn linux_unrenamed_codex_release_binary() {
        // comm is truncated to 15 chars; exe and argv0 carry the release asset name
        let exe = "/home/u/.local/bin/codex-x86_64-unknown-linux-musl";
        assert_eq!(
            linux_harness(
                "40 (codex-x86_64-un) S 1",
                Some(b"codex-x86_64-unknown-linux-musl\0"),
                Some(exe)
            ),
            CODEX
        );
        for name in [
            "codex-aarch64-unknown-linux-gnu",
            "/Users/u/bin/codex-aarch64-apple-darwin",
            "codex-x86_64-pc-windows-msvc.exe",
        ] {
            assert_eq!(Harness::from_program(name), Some(Harness::Codex), "{name}");
        }
        // a human tool that merely starts with `codex-`
        assert_eq!(
            linux_harness(
                "40 (codex-answer-o) S 1",
                Some(b"codex-answer-osd\0"),
                Some("/home/u/.local/bin/codex-answer-osd")
            ),
            Ancestry::NoHarness
        );
        assert_eq!(Harness::from_program("codex--apple-darwin"), None);
    }

    #[test]
    fn linux_exe_replaced_by_an_update_still_names_the_harness() {
        // argv0 and comm name a wrapper; only the deleted exe target is claude
        assert_eq!(
            linux_harness(
                "40 (tool) S 1",
                Some(b"/x/bin/tool\0"),
                Some("/x/real/claude (deleted)")
            ),
            CLAUDE
        );
    }

    #[test]
    fn script_hosts_by_every_name() {
        for host in [
            "/x/bin/bun.exe",
            "bunx.exe",
            "bunx",
            "/usr/bin/nodejs",
            r"C:\x\node.exe",
        ] {
            assert!(is_script_host(host), "{host}");
        }
        assert!(!is_script_host("nodejsx") && !is_script_host("/x/bunny"));
        // npm's bun is bin/bun.exe on Linux too
        let argv = b"/home/u/.npm/lib/node_modules/bun/bin/bun.exe\0/home/u/.bun/install/global/node_modules/@anthropic-ai/claude-code/cli.js\0";
        assert_eq!(linux_harness("40 (bun.exe) S 1", Some(argv), None), CLAUDE);
        // Debian's node is nodejs
        let argv = b"/usr/bin/nodejs\0/usr/lib/node_modules/@openai/codex/bin/codex.js\0";
        assert_eq!(linux_harness("40 (nodejs) S 1", Some(argv), None), CODEX);
    }

    #[test]
    fn linux_script_host_claude_agent_sdk() {
        // the Agent SDK runs its bundled Claude Code cli.js
        let argv = b"node\0/srv/app/node_modules/@anthropic-ai/claude-agent-sdk/cli.js\0--output-format\0stream-json\0";
        assert_eq!(linux_harness("40 (node) S 1", Some(argv), None), CLAUDE);
    }

    #[test]
    fn linux_lookalikes_are_no_harness() {
        // a script host running something else, a package path outside a script host
        let argv = b"node\0--inspect\0server.js\0claude\0";
        assert_eq!(
            linux_harness("40 (node) S 1", Some(argv), None),
            Ancestry::NoHarness
        );
        let argv = b"vim\0/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js\0";
        assert_eq!(
            linux_harness("40 (vim) S 1", Some(argv), Some("/usr/bin/vim")),
            Ancestry::NoHarness
        );
        assert_eq!(
            linux_harness("40 (2.1.312) S 1", None, Some("/opt/tool/versions/2.1.312")),
            Ancestry::NoHarness
        );
    }

    #[test]
    fn darwin_native_claude_by_versioned_path_and_argv0() {
        let mac = "/Users/k/.local/share/claude/versions/2.1.312";
        // exec'd by its versioned path, proc_pidpath unreadable: argv0 decides
        let t = darwin_table(&[(500, 1, "2.1.312", None, procargs2(mac, &[mac]))]);
        assert_eq!(walk(&t, 500), CLAUDE);
        // argv unreadable: the executable path decides
        let t = darwin_table(&[(500, 1, "2.1.312", Some(mac), vec![])]);
        assert_eq!(walk(&t, 500), CLAUDE);
    }

    #[test]
    fn darwin_script_host_claude_and_codex() {
        let cli = "/opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js";
        let t = darwin_table(&[(
            500,
            1,
            "node",
            Some("/opt/homebrew/bin/node"),
            procargs2("/opt/homebrew/bin/node", &["node", cli]),
        )]);
        assert_eq!(walk(&t, 500), CLAUDE);
        let t = darwin_table(&[(
            500,
            1,
            "node",
            Some("/opt/homebrew/bin/node"),
            procargs2(
                "/opt/homebrew/bin/node",
                &["node", "/opt/homebrew/bin/codex"],
            ),
        )]);
        assert_eq!(walk(&t, 500), CODEX);
        // the environment after argv is not the command line
        let mut args = procargs2("/opt/homebrew/bin/node", &["node", "server.js"]);
        args.extend_from_slice(format!("NODE_PATH={cli}\0").as_bytes());
        let t = darwin_table(&[(500, 1, "node", None, args)]);
        assert_eq!(walk(&t, 500), Ancestry::NoHarness);
    }

    #[test]
    fn live_walk_reads_this_process_table() {
        // whatever runs the tests, the walk itself must succeed here
        assert_ne!(harness_ancestor(), Ancestry::Unknown);
    }

    fn windows_table(
        rows: &[(u32, u32, &str)],
        created: &'static [(u32, u64)],
        cmdlines: &'static [(u32, &'static str)],
    ) -> WindowsTable<impl Fn(u32) -> Option<u64>, impl Fn(u32) -> Option<String>> {
        WindowsTable {
            rows: rows
                .iter()
                .map(|(pid, ppid, image)| (*pid, (*ppid, image.to_string())))
                .collect(),
            created: move |pid| created.iter().find(|(p, _)| *p == pid).map(|(_, t)| *t),
            cmdline: move |pid| {
                cmdlines
                    .iter()
                    .find(|(p, _)| *p == pid)
                    .map(|(_, c)| c.to_string())
            },
        }
    }

    #[test]
    fn windows_walk_finds_the_harness_and_ends_at_an_exited_parent() {
        // conde <- pwsh <- claude <- explorer, whose parent (userinit) exited long ago
        let rows = [
            (40, 30, "conde.exe"),
            (30, 20, "pwsh.exe"),
            (20, 10, "claude.exe"),
            (10, 6, "explorer.exe"),
        ];
        let t = windows_table(&rows, &[(40, 400), (30, 300), (20, 200), (10, 100)], &[]);
        assert_eq!(walk(&t, 40), CLAUDE);
        // a shell straight under explorer: no harness, and the dead parent is the root, not unknown
        let rows = [
            (40, 30, "conde.exe"),
            (30, 10, "pwsh.exe"),
            (10, 6, "explorer.exe"),
        ];
        let t = windows_table(&rows, &[(40, 400), (30, 300), (10, 100)], &[]);
        assert_eq!(walk(&t, 40), Ancestry::NoHarness);
        assert_eq!(t.entry(10).unwrap().ppid, 0);
    }

    #[test]
    fn windows_walk_stops_at_a_reused_parent_pid() {
        // the shell's real parent exited and its pid now belongs to a younger codex
        let rows = [
            (40, 30, "conde.exe"),
            (30, 20, "cmd.exe"),
            (20, 1, "codex.exe"),
        ];
        let t = windows_table(&rows, &[(40, 400), (30, 300), (20, 350)], &[]);
        assert_eq!(walk(&t, 40), Ancestry::NoHarness);
        // unreadable creation times (a protected process) keep the link
        let t = windows_table(&rows, &[(40, 400)], &[]);
        assert_eq!(walk(&t, 40), CODEX);
        // a process missing from the snapshot is unknown
        assert_eq!(walk(&t, 99), Ancestry::Unknown);
    }

    #[test]
    fn windows_names_cover_npm_installs() {
        let e = windows_entry(
            5,
            "Codex.EXE",
            Some(r#""C:\Users\k\AppData\Local\codex\codex.exe" app-server"#),
        );
        assert_eq!(e.names, ["codex"]);
        let e = windows_entry(
            5,
            "node.exe",
            Some(
                r#""C:\Program Files\nodejs\node.exe" C:\Users\k\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js --resume"#,
            ),
        );
        assert_eq!(e.names, ["node", "claude"]);
        assert_eq!(Harness::from_program(&e.names[1]), Some(Harness::Claude));
        let e = windows_entry(
            5,
            "node.exe",
            Some(r#"node C:\npm\node_modules\@openai\codex\bin\codex.js"#),
        );
        assert_eq!(e.names, ["node", "codex"]);
        // a script host running something else is just itself
        let e = windows_entry(5, "node.exe", Some("node server.js"));
        assert_eq!(e.names, ["node"]);
        assert_eq!(windows_argv0("  plain.exe -x"), Some("plain.exe"));
        assert_eq!(windows_argv0(""), None);
    }
}
