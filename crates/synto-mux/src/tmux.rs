use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::{Mux, MuxError, Result, SpawnSpec, Summary, TermInfo, TermRef};

/// Oldest tmux synto supports (`new-window -e`, `paste-buffer -p`, `=name:`
/// session targets).
pub const MIN_TMUX_VERSION: (u32, u32) = (3, 2);

/// How long [`Mux::kill`] waits after `SIGTERM` before `SIGKILL`.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// Prefix of the paste buffers [`Mux::send_text`] uses. tmux buffers are
/// shared by the whole server, so each call gets its own buffer: with a fixed
/// name, two concurrent sends could paste each other's text.
const BUFFER_PREFIX: &str = "synto-send";

/// Distinguishes sends from different threads of one process.
static NEXT_BUFFER: AtomicU64 = AtomicU64::new(0);

/// Session option holding the workers' summary that a dashboard's session
/// shows in its status line.
const STATUS_OPTION: &str = "@synto";

/// Name of the window that runs a dashboard.
const DASHBOARD_WINDOW: &str = "dashboard";

/// A paste buffer name no other send, in this or another process, is using.
fn buffer_name() -> String {
    let n = NEXT_BUFFER.fetch_add(1, Ordering::Relaxed);
    format!("{BUFFER_PREFIX}-{}-{n}", std::process::id())
}

/// tmux backend: every worker is a window in one tmux session that nobody
/// attaches to. Each dashboard gets a tmux session of its own
/// ([`Mux::new_dashboard`]): the dashboard runs in its first window, and the
/// workers it shows are *linked* into it, so the same window appears both
/// there and in the workers' session. Two terminals never share a dashboard
/// or drag each other from window to window, and closing a dashboard's
/// session only unlinks the workers' windows.
#[derive(Debug, Clone)]
pub struct Tmux {
    /// `-L` socket name; `None` uses the default tmux server.
    socket: Option<String>,
    session: String,
    /// Key (tmux notation, e.g. `F12`) that goes back to the dashboard from
    /// any of its windows, without the prefix.
    back_key: Option<String>,
}

impl Tmux {
    pub fn new(socket: Option<String>, session: impl Into<String>) -> Self {
        Tmux {
            socket,
            session: session.into(),
            back_key: None,
        }
    }

    /// Binds `key` (tmux notation: `F12`, `C-]`, `M-q`) to go back to the
    /// dashboard. The binding is the server's, but it only acts inside
    /// synto's dashboards: anywhere else the key reaches the program as if
    /// unbound.
    pub fn with_back_key(mut self, key: Option<String>) -> Self {
        self.back_key = key.filter(|key| !key.trim().is_empty());
        self
    }

    /// (Re)binds [`Tmux::with_back_key`]'s key. Idempotent; done whenever a
    /// dashboard starts, so a restarted server gets it back.
    fn bind_back_key(&self) -> Result<()> {
        let Some(key) = &self.back_key else {
            return Ok(());
        };
        // The dashboard is each dashboard session's first window (`^`).
        let ours = format!("#{{m:{}-dash-*,#{{session_name}}}}", self.session);
        let pass = format!("send-keys {key}");
        self.run(&[
            "bind-key",
            "-n",
            key,
            "if-shell",
            "-F",
            &ours,
            "select-window -t :^",
            &pass,
        ])?;
        Ok(())
    }

    /// Fails with an install hint if tmux is missing or older than
    /// [`MIN_TMUX_VERSION`].
    pub fn check_installed() -> Result<()> {
        let found = Command::new("tmux")
            .arg("-V")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
        check_version(found.as_deref())
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("tmux");
        if let Some(socket) = &self.socket {
            cmd.args(["-L", socket]);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let output = self.output(args)?;
        if !output.status.success() {
            return Err(MuxError::Failed {
                cmd: describe(args),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn output(&self, args: &[&str]) -> Result<Output> {
        self.command()
            .args(args)
            .output()
            .map_err(|source| MuxError::Spawn {
                cmd: describe(args),
                source,
            })
    }

    fn pane_pid(&self, pane: &str) -> Option<u32> {
        self.run(&["display-message", "-p", "-t", pane, "#{pane_pid}"])
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// `=name:` names the session exactly. Without the trailing colon tmux
    /// may resolve the target to a *window* called `name` in the caller's
    /// current session (e.g. the window running `synto` itself).
    fn session_target(&self) -> String {
        format!("={}:", self.session)
    }

    fn has_session(&self) -> Result<bool> {
        Ok(self
            .output(&["has-session", "-t", &self.session_target()])?
            .status
            .success())
    }

    /// A new window running `command`, creating synto's session (with this
    /// as its first window) if there is none.
    fn new_window(
        &self,
        name: &str,
        dir: Option<&Path>,
        env: &[(String, String)],
        command: &str,
    ) -> Result<TermRef> {
        let dir = dir.map(|dir| dir.to_string_lossy());
        let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let target = self.session_target();
        let args = |new_session: bool| {
            let mut args = if new_session {
                vec!["new-session", "-d", "-s", &self.session]
            } else {
                vec!["new-window", "-d", "-t", &target]
            };
            args.extend(["-P", "-F", "#{window_id} #{pane_id}", "-n", name]);
            if let Some(dir) = &dir {
                args.extend(["-c", dir]);
            }
            for var in &env {
                args.extend(["-e", var.as_str()]);
            }
            args.push(command);
            args
        };
        if self.has_session()? {
            return parse_pane(self.run(&args(false))?, "new-window");
        }
        match self.run(&args(true)) {
            Ok(output) => parse_pane(output, "new-session"),
            // Another synto process created the session first.
            Err(_) if self.has_session()? => parse_pane(self.run(&args(false))?, "new-window"),
            Err(err) => Err(err),
        }
    }

    /// Links `windows` into dashboard session `name` and unlinks `unwanted`
    /// from it; windows in neither list (e.g. a shell) are left alone.
    fn link_windows(&self, name: &str, windows: &[&str], unwanted: &[&str]) -> Result<()> {
        let target = format!("={name}:");
        let linked = self.run(&["list-windows", "-t", &target, "-F", "#{window_id}"])?;
        let linked: Vec<&str> = linked.lines().collect();
        // Failures are ignored: a window can close between the listing and
        // the change.
        for window in windows {
            if !linked.contains(window) {
                let _ = self.run(&["link-window", "-d", "-s", window, "-t", &target]);
            }
        }
        for window in unwanted {
            if linked.contains(window) {
                let _ = self.run(&["unlink-window", "-t", &format!("{target}{window}")]);
            }
        }
        Ok(())
    }

    /// The keys that select the window holding `pane`, e.g. `Ctrl-b 0`.
    fn keys_to(&self, pane: &str) -> Option<String> {
        let prefix = self.run(&["show-options", "-gv", "prefix"]).ok()?;
        let index = self
            .run(&["display-message", "-p", "-t", pane, "#{window_index}"])
            .ok()?;
        prefix_keys(prefix.trim(), index.trim())
    }

    /// The pane this process runs in, if it runs inside this server.
    fn own_pane(&self) -> Option<String> {
        std::env::var("TMUX_PANE")
            .ok()
            .filter(|_| self.inside_this_server())
    }

    /// Whether `pane` (in any session of this server) is in the current
    /// window of a session someone is attached to. `None` if tmux can't say.
    fn pane_visible(&self, pane: &str) -> Option<bool> {
        let shown = self
            .run(&[
                "display-message",
                "-p",
                "-t",
                pane,
                "#{&&:#{window_active},#{session_attached}}",
            ])
            .ok()?;
        Some(shown.trim() == "1")
    }

    /// Whether synto is itself running inside a client of this tmux server.
    fn inside_this_server(&self) -> bool {
        let Ok(tmux) = std::env::var("TMUX") else {
            return false;
        };
        let socket_path = tmux.split(',').next().unwrap_or_default();
        let expected = self.socket.as_deref().unwrap_or("default");
        socket_path.rsplit('/').next() == Some(expected)
    }
}

impl Mux for Tmux {
    fn spawn(&self, spec: &SpawnSpec<'_>) -> Result<TermRef> {
        self.new_window(spec.name, Some(spec.dir), spec.env, spec.command)
    }

    fn instance(&self) -> Result<Option<String>> {
        // The server's pid and start time: a restarted server (or a reused
        // pid) never matches an earlier one.
        let output = self.output(&["list-sessions", "-F", "#{pid}:#{start_time}"])?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .map(str::to_owned))
    }

    fn ensure_term(&self, name: &str, command: &str) -> Result<TermRef> {
        if self.has_session()? {
            let output = self.run(&[
                "list-windows",
                "-t",
                &self.session_target(),
                "-F",
                "#{window_id} #{pane_id} #{window_name}",
            ])?;
            for line in output.lines() {
                let mut parts = line.splitn(3, ' ');
                if let (Some(window), Some(pane), Some(window_name)) =
                    (parts.next(), parts.next(), parts.next())
                    && window_name == name
                {
                    return Ok(term_ref(window, pane));
                }
            }
        }
        self.new_window(name, None, &[], command)
    }

    fn terms(&self) -> Result<Vec<TermInfo>> {
        Ok(self.live_terms()?.1)
    }

    fn live_terms(&self) -> Result<(Option<String>, Vec<TermInfo>)> {
        // One `list-panes -a` answers both: the server's pid and start time
        // (as in `instance`) on every line, and synto's panes among all.
        let output = self.output(&[
            "list-panes",
            "-a",
            "-F",
            "#{session_name}\t#{pid}:#{start_time}\t\
             #{window_id} #{pane_id} #{pane_dead} #{pane_current_command}",
        ])?;
        if !output.status.success() {
            // No server running.
            return Ok((None, Vec::new()));
        }
        let output = String::from_utf8_lossy(&output.stdout);
        let mut server = None;
        let mut terms = Vec::new();
        for line in output.lines().filter(|line| !line.trim().is_empty()) {
            let mut fields = line.splitn(3, '\t');
            let (Some(session), Some(id), Some(pane)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(parse_error(line));
            };
            server.get_or_insert_with(|| id.to_owned());
            if session == self.session {
                terms.push(parse_term_info(pane).ok_or_else(|| parse_error(line))?);
            }
        }
        Ok((server, terms))
    }

    fn capture(&self, term: &TermRef, lines: usize) -> Result<String> {
        let (_, pane) = split(term)?;
        let start = format!("-{lines}");
        let output = self.run(&["capture-pane", "-p", "-J", "-t", pane, "-S", &start])?;
        Ok(output.trim_end().to_owned())
    }

    fn send_text(&self, term: &TermRef, text: &str) -> Result<()> {
        let (_, pane) = split(term)?;
        let buffer = buffer_name();
        self.run(&["set-buffer", "-b", &buffer, "--", text])?;
        // `-p` uses bracketed paste when the app asked for it, so multi-line
        // messages arrive as one input instead of one submit per line. `-d`
        // deletes the buffer once pasted.
        if let Err(err) = self.run(&["paste-buffer", "-p", "-d", "-b", &buffer, "-t", pane]) {
            let _ = self.run(&["delete-buffer", "-b", &buffer]);
            return Err(err);
        }
        // Give the agent's TUI a moment to absorb the paste before submitting.
        thread::sleep(Duration::from_millis(150));
        self.run(&["send-keys", "-t", pane, "Enter"])?;
        Ok(())
    }

    fn kill(&self, term: &TermRef) -> Result<()> {
        let (window, pane) = split(term)?;
        // Closing the window only sends SIGHUP to the pane's foreground
        // process group. Wrappers that sandbox an agent (e.g. declawd) can
        // survive that and leave the agent running with no window, so the
        // pane's whole process tree is signalled too. It is collected first:
        // once the pane's shell dies its children are reparented and the tree
        // can no longer be walked.
        let tree = self.pane_pid(pane).map(process_tree).unwrap_or_default();
        self.run(&["kill-window", "-t", window])?;
        terminate(&tree);
        Ok(())
    }

    /// Through tmux rather than an escape sequence from the dashboard: with
    /// tmux's default `set-clipboard external`, only tmux itself may set the
    /// terminal's clipboard (`-w`). The text is also tmux's newest paste
    /// buffer. It goes over stdin, as tmux limits the length of arguments.
    fn copy(&self, text: &str) -> Result<()> {
        let args = ["load-buffer", "-w", "-"];
        let spawn_error = |source| MuxError::Spawn {
            cmd: describe(&args),
            source,
        };
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(spawn_error)?;
        if let Some(mut stdin) = child.stdin.take() {
            // If tmux gave up early, its exit status says why.
            let _ = stdin.write_all(text.as_bytes());
        }
        let output = child.wait_with_output().map_err(spawn_error)?;
        if !output.status.success() {
            return Err(MuxError::Failed {
                cmd: describe(&args),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(())
    }

    /// A tmux session of its own (`synto-dash-<pid>`), with the dashboard in
    /// its first window. The workers' windows are linked in next to it
    /// ([`Mux::sync_dashboard`]): a window can be in several sessions, so
    /// each dashboard has its own current window, and closing it only
    /// unlinks them.
    fn new_dashboard(
        &self,
        dir: &Path,
        command: &dyn Fn(&str) -> String,
        status_line: bool,
    ) -> Result<String> {
        let base = format!("{}-dash-{}", self.session, std::process::id());
        let mut name = base.clone();
        let mut n = 1;
        while self
            .output(&["has-session", "-t", &format!("={name}:")])?
            .status
            .success()
        {
            name = format!("{base}-{n}");
            n += 1;
        }
        // However the dashboard ends, its session goes with it. A client
        // that switched here from inside tmux goes back to its own session
        // first (otherwise tmux detaches it).
        let program = format!(
            "{}; tmux switch-client -l 2>/dev/null; tmux kill-session -t {}",
            command(&name),
            sh_quote(&format!("={name}:"))
        );
        let dir = dir.to_string_lossy();
        let output = self.run(&[
            "new-session",
            "-d",
            "-s",
            &name,
            "-n",
            DASHBOARD_WINDOW,
            "-c",
            &dir,
            "-P",
            "-F",
            "#{pane_id}",
            &program,
        ])?;
        // After the session: on a fresh server there is nothing to bind on
        // before it.
        self.bind_back_key()?;
        let target = format!("={name}:");
        // The default shows the session's generated name.
        let left = format!("[{}] ", self.session);
        self.run(&["set-option", "-t", &target, "status-left", &left])?;
        if status_line {
            let keys = self
                .back_key
                .as_deref()
                .map(readable_key)
                .or_else(|| self.keys_to(output.trim()))
                .unwrap_or_default();
            let right = format!("#{{{STATUS_OPTION}}}{keys} dashboard ");
            self.run(&["set-option", "-t", &target, "status-right", &right])?;
            self.run(&["set-option", "-t", &target, "status-right-length", "120"])?;
        }
        Ok(name)
    }

    /// Inside this server the current client switches to the dashboard,
    /// which lives until it quits; otherwise the command attaches this
    /// terminal until the user detaches, which also ends the dashboard.
    fn enter_dashboard(&self, dashboard: &str) -> Result<Option<Command>> {
        let target = format!("={dashboard}:");
        if self.inside_this_server() {
            self.run(&["switch-client", "-t", &target])?;
            return Ok(None);
        }
        let mut command = self.command();
        // Set once the client is attached: tmux destroys an unattached
        // session as soon as this is on. tmux refuses to attach from inside
        // another server's session, hence no TMUX.
        command
            .args(["attach-session", "-t", &target, ";"])
            .args(["set-option", "-t", &target, "destroy-unattached", "on"])
            .env_remove("TMUX");
        Ok(Some(command))
    }

    fn close_dashboard(&self, dashboard: &str) -> Result<()> {
        self.run(&["kill-session", "-t", &format!("={dashboard}:")])?;
        Ok(())
    }

    fn sync_dashboard(&self, dashboard: &str, shown: &[TermRef], hidden: &[TermRef]) -> Result<()> {
        self.link_windows(dashboard, &windows(shown)?, &windows(hidden)?)
    }

    fn show(&self, dashboard: &str, term: &TermRef) -> Result<()> {
        let (window, pane) = split(term)?;
        self.link_windows(dashboard, &[window], &[])?;
        let target = format!("={dashboard}:{window}");
        self.run(&[
            "select-window",
            "-t",
            &target,
            ";",
            "select-pane",
            "-t",
            pane,
        ])?;
        Ok(())
    }

    fn set_status(&self, dashboard: &str, summary: &Summary) -> Result<()> {
        self.run(&[
            "set-option",
            "-t",
            &format!("={dashboard}:"),
            STATUS_OPTION,
            &status_text(summary),
        ])?;
        Ok(())
    }

    fn back_keys(&self) -> Option<String> {
        let own = self.own_pane()?;
        match &self.back_key {
            Some(key) => Some(readable_key(key)),
            None => self.keys_to(&own),
        }
    }

    fn dashboard_visible(&self) -> Option<bool> {
        self.pane_visible(&self.own_pane()?)
    }
}

/// The summary that starts a dashboard's status line, before the key back:
/// `◉ 2 need you · ● 3 running · ○ 1 idle │ `, in tmux style markup. Empty
/// when nothing is live.
fn status_text(summary: &Summary) -> String {
    let mut parts = Vec::new();
    if summary.waiting > 0 {
        parts.push(format!(
            "#[fg=yellow,bold]◉ {} need you#[default]",
            summary.waiting
        ));
    }
    if summary.running > 0 {
        parts.push(format!("● {} running", summary.running));
    }
    if summary.idle > 0 {
        parts.push(format!("○ {} idle", summary.idle));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("{} │ ", parts.join(" · "))
}

/// A tmux terminal reference: `<window id> <pane id>`.
fn term_ref(window: &str, pane: &str) -> TermRef {
    TermRef::new(format!("{window} {pane}"))
}

/// The window and pane ids in a [`term_ref`].
fn split(term: &TermRef) -> Result<(&str, &str)> {
    term.as_str()
        .split_once(' ')
        .ok_or_else(|| MuxError::Parse {
            cmd: "terminal reference".to_owned(),
            output: term.to_string(),
        })
}

/// The window ids in `terms`.
fn windows(terms: &[TermRef]) -> Result<Vec<&str>> {
    terms.iter().map(|term| Ok(split(term)?.0)).collect()
}

/// `value` single-quoted for `sh`.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// `root` and all its descendants, parents first, one `pgrep -P` per level.
fn process_tree(root: u32) -> Vec<u32> {
    let mut tree = vec![root];
    let mut level = vec![root];
    while !level.is_empty() && tree.len() < 4096 {
        let parents: Vec<String> = level.iter().map(u32::to_string).collect();
        let Ok(output) = Command::new("pgrep")
            .arg("-P")
            .arg(parents.join(","))
            .output()
        else {
            break;
        };
        level = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .filter_map(|pid| pid.parse().ok())
            .filter(|pid| !tree.contains(pid))
            .collect();
        tree.extend(&level);
    }
    tree
}

/// `SIGTERM` to every process in `pids` still alive, then `SIGKILL` to any
/// left after [`KILL_GRACE`].
fn terminate(pids: &[u32]) {
    if !signal(pids, "TERM") {
        return;
    }
    let deadline = Instant::now() + KILL_GRACE;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        if !signal(pids, "0") {
            return;
        }
    }
    signal(pids, "KILL");
}

/// Sends `-<sig>` to each of `pids`; whether any of them still existed.
fn signal(pids: &[u32], sig: &str) -> bool {
    let mut any = false;
    for pid in pids {
        any |= Command::new("kill")
            .arg(format!("-{sig}"))
            .arg(pid.to_string())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    }
    any
}

/// Checks `tmux -V` output (`None` if tmux couldn't be run).
fn check_version(found: Option<&str>) -> Result<()> {
    let (major, minor) = MIN_TMUX_VERSION;
    let install = if cfg!(target_os = "macos") {
        "brew install tmux"
    } else {
        "your package manager, e.g. `sudo apt install tmux`"
    };
    let unavailable = |found: &str| {
        MuxError::Unavailable(format!(
            "synto needs tmux {major}.{minor} or newer (found: {found}).\nInstall it with: {install}"
        ))
    };
    let Some(found) = found else {
        return Err(unavailable("none"));
    };
    // "tmux 3.5a", "tmux next-3.6"; builds from git ("tmux master") pass.
    let Some(version) = parse_version(found) else {
        return Ok(());
    };
    if version < MIN_TMUX_VERSION {
        return Err(unavailable(found));
    }
    Ok(())
}

fn parse_version(output: &str) -> Option<(u32, u32)> {
    let start = output.find(|c: char| c.is_ascii_digit())?;
    let mut parts = output[start..].split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|m| m.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// Parses `#{window_id} #{pane_id}` output.
fn parse_pane(output: String, cmd: &str) -> Result<TermRef> {
    let mut parts = output.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(window), Some(pane)) => Ok(term_ref(window, pane)),
        _ => Err(MuxError::Parse {
            cmd: cmd.to_owned(),
            output,
        }),
    }
}

fn describe(args: &[&str]) -> String {
    format!("tmux {}", args.first().copied().unwrap_or_default())
}

/// `prefix` (tmux notation, `C-a`) then `key`, readably: `Ctrl-a d`.
fn prefix_keys(prefix: &str, key: &str) -> Option<String> {
    if prefix.is_empty() || prefix == "None" {
        return None;
    }
    Some(format!("{} {key}", readable_key(prefix)))
}

/// A key in tmux notation, readably: `C-]` is `Ctrl-]`, `M-q` is `Alt-q`.
fn readable_key(key: &str) -> String {
    if let Some(rest) = key.strip_prefix("C-") {
        format!("Ctrl-{rest}")
    } else if let Some(rest) = key.strip_prefix("M-") {
        format!("Alt-{rest}")
    } else {
        key.to_owned()
    }
}

/// `#{window_id} #{pane_id} #{pane_dead} #{pane_current_command}`.
fn parse_term_info(line: &str) -> Option<TermInfo> {
    let mut parts = line.splitn(4, ' ');
    let (window, pane, dead) = (parts.next()?, parts.next()?, parts.next()?);
    Some(TermInfo {
        term: term_ref(window, pane),
        dead: dead == "1",
        current_command: parts.next().unwrap_or_default().to_owned(),
    })
}

fn parse_error(line: &str) -> MuxError {
    MuxError::Parse {
        cmd: "list-panes".to_owned(),
        output: line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// A tmux server on a private socket, killed on drop.
    struct TestServer(Tmux);

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _ = self.0.run(&["kill-server"]);
        }
    }

    fn server(name: &str) -> Option<TestServer> {
        if Command::new("tmux").arg("-V").output().is_err() {
            eprintln!("tmux not installed; skipping");
            return None;
        }
        let socket = format!("synto-test-{name}-{}", std::process::id());
        Some(TestServer(Tmux::new(Some(socket), "synto-test")))
    }

    #[test]
    fn copied_text_becomes_the_newest_buffer() {
        let Some(server) = server("copy") else {
            return;
        };
        server.0.run(&["new-session", "-d", "-s", "x"]).unwrap();
        // Longer than a tmux command may be.
        let text = "-b `x` $HOME; 日本\n".repeat(2000);
        server.0.copy(&text).unwrap();
        assert_eq!(server.0.run(&["show-buffer"]).unwrap(), text);
    }

    fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn version_check() {
        assert_eq!(parse_version("tmux 3.5a"), Some((3, 5)));
        assert_eq!(parse_version("tmux next-3.6"), Some((3, 6)));
        assert_eq!(parse_version("tmux 3.10"), Some((3, 10)));
        assert_eq!(parse_version("tmux master"), None);
        assert!(check_version(Some("tmux 3.5a")).is_ok());
        assert!(check_version(Some("tmux 3.2")).is_ok());
        assert!(check_version(Some("tmux master")).is_ok());
        let old = check_version(Some("tmux 2.9a")).unwrap_err().to_string();
        assert!(
            old.contains("needs tmux 3.2 or newer (found: tmux 2.9a)"),
            "{old}"
        );
        let missing = check_version(None).unwrap_err().to_string();
        assert!(missing.contains("(found: none)") && missing.contains("Install it with"));
    }

    #[test]
    fn spawn_capture_send_kill() {
        let Some(server) = server("lifecycle") else {
            return;
        };
        let tmux = &server.0;
        assert!(tmux.terms().unwrap().is_empty());

        let dir = tempfile::tempdir().unwrap();
        let env = [("SYNTO_TEST_VAR".to_owned(), "hello-env".to_owned())];
        let pane = tmux
            .spawn(&SpawnSpec {
                name: "t1",
                dir: dir.path(),
                command: "echo \"$SYNTO_TEST_VAR\"; cat",
                env: &env,
            })
            .unwrap();
        let (window, pane_id) = split(&pane).unwrap();
        assert!(window.starts_with('@') && pane_id.starts_with('%'));
        assert!(tmux.terms().unwrap().iter().any(|p| p.term == pane));

        assert!(wait_for(|| tmux
            .capture(&pane, 50)
            .unwrap()
            .contains("hello-env")));
        tmux.send_text(&pane, "ping-from-synto").unwrap();
        assert!(wait_for(|| {
            tmux.capture(&pane, 50)
                .unwrap()
                .matches("ping-from-synto")
                .count()
                >= 2
        }));

        tmux.kill(&pane).unwrap();
        assert!(!tmux.terms().unwrap().iter().any(|p| p.term == pane));
    }

    #[test]
    fn concurrent_sends_reach_their_own_panes() {
        let Some(server) = server("concurrent-send") else {
            return;
        };
        let tmux = &server.0;
        let dir = tempfile::tempdir().unwrap();
        let panes: Vec<TermRef> = ["a", "b", "c"]
            .iter()
            .map(|name| {
                tmux.spawn(&SpawnSpec {
                    name,
                    dir: dir.path(),
                    command: "cat",
                    env: &[],
                })
                .unwrap()
            })
            .collect();

        const SENDS: usize = 5;
        thread::scope(|scope| {
            for (i, pane) in panes.iter().enumerate() {
                scope.spawn(move || {
                    for n in 0..SENDS {
                        tmux.send_text(pane, &format!("msg-for-{i}-{n}")).unwrap();
                    }
                });
            }
        });

        for (i, pane) in panes.iter().enumerate() {
            let own = format!("msg-for-{i}-{}", SENDS - 1);
            assert!(
                wait_for(|| tmux.capture(pane, 100).unwrap().contains(&own)),
                "pane {i} never got its last message"
            );
            let screen = tmux.capture(pane, 100).unwrap();
            for other in (0..panes.len()).filter(|&j| j != i) {
                assert!(
                    !screen.contains(&format!("msg-for-{other}-")),
                    "pane {i} got pane {other}'s message:\n{screen}"
                );
            }
        }
        let buffers = tmux.run(&["list-buffers", "-F", "#{buffer_name}"]).unwrap();
        assert!(
            !buffers.contains(BUFFER_PREFIX),
            "leaked buffers: {buffers}"
        );
    }

    #[test]
    fn kill_reaps_children_that_ignore_hangup() {
        let Some(server) = server("reap") else {
            return;
        };
        let tmux = &server.0;
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        // Like declawd: a child that survives the SIGHUP from kill-window.
        let pane = tmux
            .spawn(&SpawnSpec {
                name: "stubborn",
                dir: dir.path(),
                command: &format!(
                    "sh -c 'trap \"\" HUP; exec sleep 300' & echo $! > {}; wait",
                    pid_file.display()
                ),
                env: &[],
            })
            .unwrap();
        assert!(wait_for(
            || std::fs::read_to_string(&pid_file).is_ok_and(|pid| !pid.trim().is_empty())
        ));
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        tmux.kill(&pane).unwrap();
        assert!(!signal(&[pid], "0"), "child {pid} survived");
    }

    #[test]
    fn instance_is_stable_per_server() {
        let Some(server) = server("server-id") else {
            return;
        };
        let tmux = &server.0;
        assert_eq!(tmux.instance().unwrap(), None);
        tmux.ensure_term("dash", "cat").unwrap();
        let id = tmux.instance().unwrap().unwrap();
        assert!(id.contains(':'), "{id}");
        assert_eq!(tmux.instance().unwrap(), Some(id.clone()));
        let (live_id, panes) = tmux.live_terms().unwrap();
        assert_eq!(live_id, Some(id));
        assert_eq!(panes, tmux.terms().unwrap());
        assert_eq!(panes.len(), 1);
    }

    #[test]
    fn ensure_term_creates_once() {
        let Some(server) = server("ensure") else {
            return;
        };
        let tmux = &server.0;
        let first = tmux.ensure_term("dash", "cat").unwrap();
        assert_eq!(tmux.ensure_term("dash", "cat").unwrap(), first);
        let other = tmux.ensure_term("other window", "cat").unwrap();
        assert_ne!(other, first);
        assert_eq!(tmux.ensure_term("other window", "cat").unwrap(), other);
    }

    #[test]
    fn status_text_counts_what_needs_attention() {
        let summary = Summary {
            waiting: 1,
            running: 2,
            idle: 1,
        };
        assert_eq!(
            status_text(&summary),
            "#[fg=yellow,bold]◉ 1 need you#[default] · ● 2 running · ○ 1 idle │ "
        );
        assert_eq!(status_text(&Summary::default()), "");
    }

    #[test]
    fn prefix_keys_follow_the_users_settings() {
        assert_eq!(prefix_keys("C-b", "d").as_deref(), Some("Ctrl-b d"));
        assert_eq!(prefix_keys("C-a", "L").as_deref(), Some("Ctrl-a L"));
        assert_eq!(prefix_keys("M-Space", "d").as_deref(), Some("Alt-Space d"));
        assert_eq!(prefix_keys("None", "d"), None);
        assert_eq!(readable_key("F12"), "F12");
        assert_eq!(readable_key("C-]"), "Ctrl-]");
    }

    #[test]
    fn back_key_acts_only_in_dashboards() {
        let Some(server) = server("back-key") else {
            return;
        };
        let tmux =
            Tmux::new(server.0.socket.clone(), "synto-test").with_back_key(Some("F12".to_owned()));
        tmux.ensure_term("worker", "cat").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let dash = tmux
            .new_dashboard(dir.path(), &|_| "cat".to_owned(), true)
            .unwrap();
        let binding = tmux.run(&["list-keys", "-T", "root", "F12"]).unwrap();
        assert!(
            binding.contains("#{m:synto-test-dash-*,#{session_name}}")
                && binding.contains("select-window -t :^")
                && binding.contains("send-keys F12"),
            "{binding}"
        );
        let right = tmux
            .run(&[
                "show-options",
                "-v",
                "-t",
                &format!("={dash}:"),
                "status-right",
            ])
            .unwrap();
        assert!(right.contains("F12 dashboard"), "{right}");
        // An empty key means none.
        assert!(
            Tmux::new(None, "x")
                .with_back_key(Some(" ".to_owned()))
                .back_key
                .is_none()
        );
    }

    fn shown(tmux: &Tmux, session: &str) -> String {
        tmux.run(&[
            "display-message",
            "-p",
            "-t",
            &format!("={session}:"),
            "#{@synto}",
        ])
        .unwrap()
        .trim()
        .to_owned()
    }

    fn windows(tmux: &Tmux, session: &str) -> Vec<String> {
        tmux.run(&[
            "list-windows",
            "-t",
            &format!("={session}:"),
            "-F",
            "#{window_name}",
        ])
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
    }

    #[test]
    fn dashboards_are_sessions_with_linked_workers() {
        let Some(server) = server("dashboard") else {
            return;
        };
        let tmux = &server.0;
        let a = tmux.ensure_term("a", "cat").unwrap();
        let b = tmux.ensure_term("b", "cat").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let one = tmux
            .new_dashboard(dir.path(), &|name| format!("echo {name}; cat"), true)
            .unwrap();
        let two = tmux
            .new_dashboard(dir.path(), &|_| "cat".to_owned(), false)
            .unwrap();
        assert!(one.starts_with("synto-test-dash-"), "{one}");
        assert_ne!(one, two);
        assert_eq!(windows(tmux, &one), ["dashboard"]);
        assert!(wait_for(|| tmux
            .run(&["capture-pane", "-p", "-t", &format!("={one}:")])
            .unwrap()
            .contains(&one)));

        // Each dashboard links its own workers; the workers' session is
        // unchanged and still lists each pane once.
        tmux.sync_dashboard(&one, &[a.clone(), b.clone()], &[])
            .unwrap();
        tmux.show(&two, &b).unwrap();
        assert_eq!(windows(tmux, &one), ["dashboard", "a", "b"]);
        assert_eq!(windows(tmux, &two), ["dashboard", "b"]);
        assert_eq!(tmux.terms().unwrap().len(), 2);
        tmux.sync_dashboard(&one, std::slice::from_ref(&b), std::slice::from_ref(&a))
            .unwrap();
        assert_eq!(windows(tmux, &one), ["dashboard", "b"]);

        tmux.set_status(
            &one,
            &Summary {
                running: 1,
                ..Summary::default()
            },
        )
        .unwrap();
        assert_eq!(shown(tmux, &one), "● 1 running │");
        assert_eq!(shown(tmux, &two), "");
        let right = tmux
            .run(&[
                "show-options",
                "-v",
                "-t",
                &format!("={one}:"),
                "status-right",
            ])
            .unwrap();
        assert!(
            right.starts_with("#{@synto}") && right.contains(" dashboard"),
            "{right}"
        );

        // Closing a dashboard leaves the workers running.
        tmux.close_dashboard(&one).unwrap();
        assert_eq!(windows(tmux, "synto-test"), ["a", "b"]);
        assert!(tmux.enter_dashboard(&two).unwrap().is_some());
    }
}
