//! Opening agents' terminals: here, side by side in one tmux view, or one terminal tab each.
//! The terminal is detected at runtime, from the environment, on WSL and macOS alike.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::app::{self, APP};
use crate::config::Config;
use crate::palette::{self, Palette, Rgb, Selection, ThemeName};
use crate::state::{AgentState, State};
use crate::tmux::Tmux;

/// The one tmux session `pitwall` owns. Each pane attaches to an agent's own session, so closing
/// the view never stops an agent. It is not `engineers-view`, so `eng` and `pitwall` never replace
/// each other's view.
pub const VIEW: &str = app::tmux_name!("view");
/// The pane option that names the agent a view pane shows, read by the border title.
const AGENT_OPTION: &str = app::option!("agent");

/// How a process that tmux or a terminal starts runs this binary again. It starts with the
/// server's or a fresh environment and cwd, from which it would resolve another workspace or none,
/// so it is always told the workspace.
#[derive(Debug, Clone, Copy)]
pub struct Child<'a> {
    pub exe: &'a Path,
    pub workspace: &'a str,
}

impl Child<'_> {
    /// `<exe> --workspace <name> <args…>`.
    pub fn argv(&self, args: &[&str]) -> Vec<String> {
        [
            self.exe.to_string_lossy().into_owned(),
            "--workspace".into(),
            self.workspace.into(),
        ]
        .into_iter()
        .chain(args.iter().map(|a| a.to_string()))
        .collect()
    }
}

/// Hands this terminal to a session. Inside the same tmux server that is `switch-client`, never
/// a nested attach; from outside (or from a different tmux server) it runs `attach-session` with
/// `TMUX` unset.
pub fn attach(tmux: &Tmux, name: &str) -> Result<()> {
    if !tmux.has_session(name)? {
        bail!("{name} is not running. Start it with: {APP} start {name}");
    }
    let target = format!("={name}");
    if tmux.is_current_server() {
        return tmux.run(&["switch-client", "-t", &target]).map(drop);
    }
    let prefix = tmux.prefix();
    let status = Command::new(&prefix[0])
        .env_remove("TMUX")
        .args(&prefix[1..])
        .args(["attach-session", "-t", &target])
        .status()
        .context("running tmux attach-session")?;
    if !status.success() {
        bail!("tmux attach-session -t {target} exited with {status}");
    }
    Ok(())
}

/// Builds the `pitwall-view` session with one pane per agent, tiled, each titled by
/// `pitwall title`. Replaces an earlier `pitwall-view`, and only that session.
pub fn build_split(tmux: &Tmux, theme: &Selection, child: &Child, names: &[String]) -> Result<()> {
    if names.is_empty() {
        bail!("nothing to show: no agent is running");
    }
    for name in names {
        if !tmux.has_session(name)? {
            bail!("{name} is not running. Start it with: {APP} start {name}");
        }
        // Clear any leftover guide on watched sessions so pitwall-view panes don't show a stale
        // bar.
        crate::guide::take(tmux, name).with_context(|| format!("clearing the guide on {name}"))?;
    }
    if tmux.has_session(VIEW)? {
        tmux.kill_session(VIEW)?;
    }
    // Given as separate words, tmux runs the command directly instead of through the user's default
    // shell, whose startup files must not decide whether a view pane lives. Each pane runs
    // `pitwall follow`, which attaches and reattaches if the agent session stops and starts again.
    let watch_argv = |name: &str| -> Vec<String> {
        ["env", "-u", "TMUX"]
            .map(String::from)
            .into_iter()
            .chain(child.argv(&["follow", name]))
            .collect()
    };
    let with = |head: &[&str], name: &str| -> Vec<String> {
        head.iter()
            .map(|s| s.to_string())
            .chain(watch_argv(name))
            .collect()
    };
    let first = tmux.run(&with(
        &["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", VIEW],
        &names[0],
    ))?;
    tmux.run(&[
        "set-option",
        "-p",
        "-t",
        first.trim(),
        AGENT_OPTION,
        &names[0],
    ])?;
    let target = format!("={VIEW}:");
    for name in &names[1..] {
        let pane = tmux.run(&with(
            &["split-window", "-P", "-F", "#{pane_id}", "-t", &target],
            name,
        ))?;
        tmux.run(&["set-option", "-p", "-t", pane.trim(), AGENT_OPTION, name])?;
        // Re-tile after each split, or tmux runs out of room for the next one.
        tmux.run(&["select-layout", "-t", &target, "tiled"])?;
    }
    let window = format!("={VIEW}:");
    let title = format!(
        "#({} #{{{AGENT_OPTION}}})",
        shell_join(&child.argv(&["title"]))
    );
    let options: [(&str, &str, String); 7] = [
        ("-w", "pane-border-status", "top".into()),
        ("-w", "pane-border-format", title),
        (
            "-w",
            "pane-border-style",
            format!("fg={}", theme.tmux(|p| p.border)),
        ),
        (
            "-w",
            "pane-active-border-style",
            format!("fg={}", theme.tmux(|p| p.accent)),
        ),
        ("", "status", "off".into()),
        ("", "status-interval", "3".into()),
        // Mouse on in the view only, so a click picks a pane and the wheel scrolls it.
        ("", "mouse", "on".into()),
    ];
    for (scope, option, value) in &options {
        let mut args = vec!["set-option"];
        if !scope.is_empty() {
            args.push(scope);
        }
        args.extend(["-t", &window, option, value]);
        tmux.run(&args)?;
    }
    tmux.run(&["select-layout", "-t", &window, "tiled"])
        .map(drop)
}

const WATCH_POLL: Duration = Duration::from_millis(500);

/// Runs inside a `pitwall-view` pane: attaches to `name`, and if that session stops or is killed,
/// keeps the pane alive with a clear status message and reattaches automatically when `name`
/// comes back.
pub fn follow(tmux: &Tmux, name: &str) -> Result<()> {
    let target = format!("={name}");
    let mut waiting_shown = false;
    loop {
        if tmux.has_session(name).unwrap_or(false) {
            waiting_shown = false;
            let prefix = tmux.prefix();
            // The exit status says nothing useful (the session may just have ended); a failure to
            // start tmux at all is an error, not a reason to retry forever.
            Command::new(&prefix[0])
                .env_remove("TMUX")
                .args(&prefix[1..])
                .args(["attach-session", "-t", &target])
                .status()
                .with_context(|| format!("running {} attach-session", prefix[0]))?;
            // Avoid a tight loop if the inner attach exited while the session still exists, and
            // exit cleanly if the pane's stdout is already closed.
            if tmux.has_session(name).unwrap_or(false) {
                if io::stdout().flush().is_err() {
                    return Ok(());
                }
                thread::sleep(WATCH_POLL);
                continue;
            }
        }
        if !waiting_shown {
            let mut out = io::stdout();
            if write!(
                out,
                "\x1b[2J\x1b[H\r\n  {name} is stopped — waiting for it to start again...\r\n  (run `{APP} start {name}` to bring it back)\r\n"
            )
            .is_err()
                || out.flush().is_err()
            {
                return Ok(());
            }
            waiting_shown = true;
        }
        thread::sleep(WATCH_POLL);
    }
}

/// One line for a view pane's border, in tmux style syntax: the agent, its kind or model, its
/// state and what it is on. The state's colour leads, so a pane reads at a glance.
pub fn title(s: &AgentState, theme: &Selection) -> String {
    let colour = theme.tmux(state_slot(&s.state));
    let mut parts = vec![
        s.model.clone().unwrap_or_else(|| s.kind.to_string()),
        s.state.to_string(),
    ];
    if let Some(on) =
        s.on.as_deref()
            .and_then(crate::kinds::transcript::first_line)
    {
        parts.push(crate::kinds::transcript::cut(&on, 50));
    }
    // `#` starts a tmux format, so text from a prompt must not carry one through.
    let rest = parts.join(" · ").replace('#', "##");
    format!(
        "#[fg={colour},bold] {} #[nobold,fg={}]· {rest} ",
        s.name,
        theme.tmux(|p| p.text)
    )
}

/// The workspace's theme, for what tmux draws. Never fails: tmux shows a pane border whatever
/// happens, and a loaded config has already had its theme checked.
pub fn theme(config: &Config) -> Selection {
    config
        .theme
        .selection(palette::no_color())
        .unwrap_or(Selection {
            name: ThemeName::NeonRain,
            palette: Some(palette::NEON_RAIN),
        })
}

fn state_slot(state: &State) -> fn(&Palette) -> Rgb {
    match state {
        State::Working => |p| p.working,
        State::Waiting => |p| p.waiting,
        State::Idle => |p| p.idle,
        State::Stopped => |p| p.stopped,
        State::Unknown(_) => |p| p.unknown,
    }
}

/// What this machine opens tabs with, found from the environment.
#[derive(Debug, PartialEq)]
pub enum Tabs {
    WindowsTerminal { wt: PathBuf, distro: String },
    ITerm,
    TerminalApp,
}

/// The facts `detect` decides from, gathered once so the decision can be tested.
#[derive(Debug, Default)]
pub struct TermEnv {
    pub os: &'static str,
    pub wsl_distro: Option<String>,
    pub term_program: Option<String>,
    pub wt: Option<PathBuf>,
}

impl TermEnv {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let wsl_distro = var("WSL_DISTRO_NAME");
        let wt = wsl_distro.as_ref().and_then(|_| find_wt());
        Self {
            os: std::env::consts::OS,
            wsl_distro,
            term_program: var("TERM_PROGRAM"),
            wt,
        }
    }
}

pub fn detect(env: &TermEnv) -> Result<Tabs> {
    if let Some(distro) = &env.wsl_distro {
        let wt = env.wt.clone().context(
            "wt.exe not found on PATH or under /mnt/c/Users/*/AppData/Local/Microsoft/WindowsApps",
        )?;
        return Ok(Tabs::WindowsTerminal {
            wt,
            distro: distro.clone(),
        });
    }
    if env.os == "macos" {
        match env.term_program.as_deref() {
            Some("iTerm.app") => return Ok(Tabs::ITerm),
            Some("Apple_Terminal") => return Ok(Tabs::TerminalApp),
            _ => {}
        }
    }
    bail!(
        "tabs open in Windows Terminal on WSL, or iTerm2 or Terminal.app on macOS; this terminal \
         is {} on {}. Use --split to see them side by side here",
        env.term_program.as_deref().unwrap_or("unknown"),
        env.os
    )
}

/// The commands that open one tab (a window in Terminal.app) per agent, each running
/// `pitwall --workspace <ws> attach <name>`: a new tab has none of this shell's context.
pub fn tab_commands(tabs: &Tabs, child: &Child, names: &[String]) -> Vec<Vec<String>> {
    names
        .iter()
        .map(|name| (name, child.argv(&["attach", name])))
        .map(|(name, attach)| match tabs {
            Tabs::WindowsTerminal { wt, distro } => [
                wt.to_string_lossy().into_owned(),
                "-w".into(),
                "0".into(),
                "new-tab".into(),
                "--title".into(),
                name.clone(),
                "wsl.exe".into(),
                "-d".into(),
                distro.clone(),
                "--".into(),
            ]
            .into_iter()
            .chain(attach)
            .collect(),
            Tabs::ITerm => osascript(&format!(
                "tell application \"iTerm2\" to tell current window to create tab with default \
                 profile command \"{}\"",
                applescript_escape(&shell_join(&attach))
            )),
            // Terminal.app has no scriptable tabs; `do script` opens a window.
            Tabs::TerminalApp => osascript(&format!(
                "tell application \"Terminal\" to do script \"{}\"",
                applescript_escape(&shell_join(&attach))
            )),
        })
        .collect()
}

pub fn open_tabs(tabs: &Tabs, child: &Child, names: &[String]) -> Result<()> {
    for cmd in tab_commands(tabs, child, names) {
        let status = Command::new(&cmd[0])
            .args(&cmd[1..])
            .status()
            .with_context(|| format!("running {}", cmd[0]))?;
        if !status.success() {
            bail!("{} exited with {status}", cmd[0]);
        }
    }
    Ok(())
}

fn osascript(script: &str) -> Vec<String> {
    vec!["osascript".into(), "-e".into(), script.into()]
}

fn find_wt() -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join("wt.exe"))
        .find(|p| p.is_file());
    on_path.or_else(|| {
        std::fs::read_dir("/mnt/c/Users")
            .ok()?
            .filter_map(Result::ok)
            .map(|u| u.path().join("AppData/Local/Microsoft/WindowsApps/wt.exe"))
            .find(|p| p.exists())
    })
}

/// Single quotes for sh, with any single quote closed, escaped and reopened.
pub fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-=:@%+,".contains(&b))
    {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

fn shell_join(words: &[String]) -> String {
    words
        .iter()
        .map(|w| shell_quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

fn applescript_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    fn child(exe: &str) -> Child<'_> {
        Child {
            exe: Path::new(exe),
            workspace: "acme",
        }
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("/usr/bin/pitwall"), "/usr/bin/pitwall");
        assert_eq!(shell_quote("=E1"), "=E1");
        assert_eq!(shell_quote("my dir"), "'my dir'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(applescript_escape(r#"a "b" \c"#), r#"a \"b\" \\c"#);
    }

    #[test]
    fn wsl_uses_windows_terminal() {
        let env = TermEnv {
            os: "linux",
            wsl_distro: Some("Ubuntu".into()),
            wt: Some("/mnt/c/wt.exe".into()),
            ..TermEnv::default()
        };
        let tabs = detect(&env).unwrap();
        let cmds = tab_commands(
            &tabs,
            &child("/home/x/.cargo/bin/pitwall"),
            &names(&["E1", "W2"]),
        );
        assert_eq!(
            cmds[1].join(" "),
            "/mnt/c/wt.exe -w 0 new-tab --title W2 wsl.exe -d Ubuntu -- \
             /home/x/.cargo/bin/pitwall --workspace acme attach W2"
        );
    }

    #[test]
    fn wsl_without_wt_says_where_it_looked() {
        let env = TermEnv {
            os: "linux",
            wsl_distro: Some("Ubuntu".into()),
            ..TermEnv::default()
        };
        assert!(
            detect(&env)
                .unwrap_err()
                .to_string()
                .contains("WindowsApps")
        );
    }

    #[test]
    fn macos_iterm_and_terminal_app() {
        let exe = child("/home/x/.cargo/bin/pitwall");
        let iterm = TermEnv {
            os: "macos",
            term_program: Some("iTerm.app".into()),
            ..TermEnv::default()
        };
        let cmd = &tab_commands(&detect(&iterm).unwrap(), &exe, &names(&["E1"]))[0];
        assert_eq!(cmd[..2], ["osascript", "-e"]);
        assert_eq!(
            cmd[2],
            "tell application \"iTerm2\" to tell current window to create tab with default \
             profile command \"/home/x/.cargo/bin/pitwall --workspace acme attach E1\""
        );
        let apple = TermEnv {
            os: "macos",
            term_program: Some("Apple_Terminal".into()),
            ..TermEnv::default()
        };
        let cmd = &tab_commands(
            &detect(&apple).unwrap(),
            &child("/home/x y/pitwall"),
            &names(&["E1"]),
        )[0];
        assert_eq!(
            cmd[2],
            "tell application \"Terminal\" to do script \"'/home/x y/pitwall' --workspace acme \
             attach E1\""
        );
    }

    /// A tab starts with a fresh environment, so every tab command names the workspace (L11).
    #[test]
    fn every_tab_command_carries_the_workspace() {
        let env = [
            TermEnv {
                os: "linux",
                wsl_distro: Some("Ubuntu".into()),
                wt: Some("/mnt/c/wt.exe".into()),
                ..TermEnv::default()
            },
            TermEnv {
                os: "macos",
                term_program: Some("iTerm.app".into()),
                ..TermEnv::default()
            },
            TermEnv {
                os: "macos",
                term_program: Some("Apple_Terminal".into()),
                ..TermEnv::default()
            },
        ];
        for env in env {
            let tabs = detect(&env).unwrap();
            for cmd in tab_commands(&tabs, &child("/bin/pitwall"), &names(&["E1", "G2"])) {
                let line = cmd.join(" ");
                assert!(line.contains("pitwall --workspace acme attach "), "{line}");
            }
        }
    }

    #[test]
    fn other_terminals_get_a_clear_message() {
        let env = TermEnv {
            os: "macos",
            term_program: Some("WezTerm".into()),
            ..TermEnv::default()
        };
        let err = detect(&env).unwrap_err().to_string();
        assert!(err.contains("WezTerm") && err.contains("--split"), "{err}");
        let linux = TermEnv {
            os: "linux",
            ..TermEnv::default()
        };
        assert!(detect(&linux).is_err());
    }

    #[test]
    fn titles_colour_the_state_and_escape_hashes() {
        let mut s = AgentState::stopped("G1", "antigravity");
        s.state = State::Working;
        s.model = Some("gpt-6.2-sol".into());
        s.on = Some("fix #42 · ct-upload".into());
        let classic = Selection {
            name: ThemeName::Classic,
            palette: Some(palette::CLASSIC),
        };
        assert!(title(&s, &Selection::MONO).starts_with("#[fg=default,bold] G1 "));
        assert_eq!(
            title(&s, &classic),
            format!(
                "#[fg={},bold] G1 #[nobold,fg={}]· gpt-6.2-sol · working · fix ##42 · ct-upload ",
                palette::CLASSIC.working,
                palette::CLASSIC.text
            )
        );
    }
}
