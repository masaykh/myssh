//! Terminal multiplexers on the server (tmux, GNU screen): one client tab = one multiplexer session.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mux {
    #[default]
    None,
    Tmux,
    Screen,
    /// tmux in control mode (`tmux -C`): windows and panes are drawn by myssh, see [`crate::tmux_cc`].
    #[serde(rename = "tmux-native")]
    TmuxNative,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxSession {
    pub name: String,
    /// tmux only.
    pub windows: Option<u32>,
    /// Some client is attached right now.
    pub attached: bool,
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl Mux {
    pub fn label(self) -> &'static str {
        match self {
            Mux::None => "shell",
            Mux::Tmux => "tmux",
            Mux::Screen => "screen",
            Mux::TmuxNative => "tmux (native)",
        }
    }

    /// The server-side program family: native tmux lists and kills the same sessions as tmux.
    pub fn family(self) -> Mux {
        match self {
            Mux::TmuxNative => Mux::Tmux,
            m => m,
        }
    }

    /// Control-mode tab: no pty, the stream is the tmux protocol.
    pub fn is_native(self) -> bool {
        self == Mux::TmuxNative
    }

    /// Command for the session channel: attach to `name`, creating it if needed. Falls back to a
    /// login shell (with a note) when the multiplexer is not installed.
    pub fn attach_command(self, name: &str) -> Option<String> {
        let (bin, cmd) = match self {
            Mux::None => return None,
            // -u: UTF-8 even without a locale (no pty, so tmux cannot ask the terminal). Without tmux
            // there is no shell to fall back to: the stream must stay protocol-only.
            Mux::TmuxNative => {
                return Some(format!(
                    "if command -v tmux >/dev/null 2>&1; then exec tmux -u -C new-session -A -s {}; \
                     else echo 'myssh: tmux is not installed on this host'; exit 127; fi",
                    quote(name)
                ))
            }
            // -A: attach if it exists, else create.
            Mux::Tmux => ("tmux", format!("tmux new-session -A -s {}", quote(name))),
            // -x: share with other displays; -RR: reattach or create; -S names a new session.
            Mux::Screen => ("screen", format!("screen -xRR -S {}", quote(name))),
        };
        Some(format!(
            "if command -v {bin} >/dev/null 2>&1; then exec {cmd}; \
             else printf '\\r\\nmyssh: {bin} is not installed on this host; starting a normal shell.\\r\\n\\r\\n'; exec \"${{SHELL:-/bin/sh}}\" -l; fi"
        ))
    }

    /// Lists sessions; output is parsed by [`Mux::parse_list`]. Never fails (no server = empty).
    pub fn list_command(self) -> Option<&'static str> {
        match self.family() {
            Mux::None | Mux::TmuxNative => None,
            Mux::Tmux => Some("tmux list-sessions -F '#{session_name}\t#{session_windows}\t#{session_attached}' 2>/dev/null; true"),
            Mux::Screen => Some("screen -ls 2>/dev/null; true"),
        }
    }

    pub fn kill_command(self, name: &str) -> Option<String> {
        match self.family() {
            Mux::None | Mux::TmuxNative => None,
            Mux::Tmux => Some(format!("tmux kill-session -t {}", quote(&format!("={name}")))),
            Mux::Screen => Some(format!("screen -S {} -X quit", quote(name))),
        }
    }

    pub fn parse_list(self, out: &str) -> Vec<MuxSession> {
        let mut v = Vec::new();
        match self.family() {
            Mux::None | Mux::TmuxNative => {}
            Mux::Tmux => {
                for l in out.lines() {
                    let mut f = l.split('\t');
                    let (Some(name), Some(win), Some(att)) = (f.next(), f.next(), f.next()) else { continue };
                    v.push(MuxSession { name: name.into(), windows: win.trim().parse().ok(), attached: att.trim() != "0" });
                }
            }
            Mux::Screen => {
                // "\t12345.name\t(01/02/26 10:00:00)\t(Detached)"
                for l in out.lines().filter(|l| l.starts_with('\t')) {
                    let mut f = l.trim().split('\t');
                    let Some(id) = f.next() else { continue };
                    let Some((pid, name)) = id.split_once('.') else { continue };
                    if pid.parse::<u32>().is_err() {
                        continue;
                    }
                    let attached = l.contains("(Attached)") || l.contains("(Multi, attached)");
                    v.push(MuxSession { name: name.into(), windows: None, attached });
                }
            }
        }
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        let c = Mux::Tmux.attach_command("it's").unwrap();
        assert!(c.contains(r"tmux new-session -A -s 'it'\''s'"), "{c}");
        assert!(Mux::None.attach_command("x").is_none());
        assert!(Mux::Screen.attach_command("main").unwrap().contains("screen -xRR -S 'main'"));
        assert_eq!(Mux::Tmux.kill_command("a").unwrap(), "tmux kill-session -t '=a'");
        assert!(Mux::TmuxNative.attach_command("m").unwrap().contains("exec tmux -u -C new-session -A -s 'm'"));
        assert_eq!(Mux::TmuxNative.kill_command("a"), Mux::Tmux.kill_command("a"));
    }

    #[test]
    fn parse() {
        let t = Mux::Tmux.parse_list("main\t3\t1\nwork\t1\t0\n");
        assert_eq!(t, vec![
            MuxSession { name: "main".into(), windows: Some(3), attached: true },
            MuxSession { name: "work".into(), windows: Some(1), attached: false },
        ]);
        let s = Mux::Screen.parse_list(
            "There are screens on:\n\t2477.main\t(11/25/26 10:00:00)\t(Attached)\n\t1999.pts-0.host\t(Detached)\n2 Sockets in /run/screen/S-me.\n",
        );
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].name.as_str(), s[0].attached), ("main", true));
        assert_eq!((s[1].name.as_str(), s[1].attached), ("pts-0.host", false));
        assert!(Mux::Tmux.parse_list("").is_empty());
    }
}
