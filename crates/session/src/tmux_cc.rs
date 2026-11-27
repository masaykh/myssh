//! tmux control mode (`tmux -C`): the server sends structured lines instead of a drawn screen, so the
//! client can show tmux windows and panes natively (one terminal emulator per pane).
//!
//! This module is transport-free: [`Parser`] turns the byte stream into [`Msg`]s, [`parse_layout`]
//! reads window layouts, and the `cmd_*` helpers build command lines to write back.

/// One pane's rectangle inside its window, in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneGeom {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// `%output %<pane> …`, already unescaped.
    Output { pane: u32, data: Vec<u8> },
    /// A `%begin … %end/%error` block. `ours` = reply to a command this client sent (flag 1); replies
    /// arrive in the order the commands were sent.
    Reply { ok: bool, ours: bool, lines: Vec<Vec<u8>> },
    /// Any other `%notification`, split into its name (without `%`) and the rest of the line.
    Notify { name: String, args: String },
    /// `%exit [reason]`: the control client is detaching; the channel closes next.
    Exit(Option<String>),
    /// Text outside the protocol (e.g. an error from the shell before tmux started).
    Stray(Vec<u8>),
}

/// Incremental line parser for the control-mode stream.
#[derive(Default)]
pub struct Parser {
    partial: Vec<u8>,
    block: Option<(bool, Vec<Vec<u8>>)>,
}

impl Parser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Msg> {
        let mut out = Vec::new();
        let mut buf = std::mem::take(&mut self.partial);
        buf.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(n) = buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + n;
            let mut line = &buf[start..end];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            if let Some(m) = self.line(line) {
                out.push(m);
            }
            start = end + 1;
        }
        buf.drain(..start);
        self.partial = buf;
        out
    }

    fn line(&mut self, line: &[u8]) -> Option<Msg> {
        if let Some((ours, lines)) = &mut self.block {
            // Inside a block only a matching %end/%error ends it; anything else is command output.
            let ok = line.starts_with(b"%end ");
            if ok || line.starts_with(b"%error ") {
                let msg = Msg::Reply { ok, ours: *ours, lines: std::mem::take(lines) };
                self.block = None;
                return Some(msg);
            }
            lines.push(line.to_vec());
            return None;
        }
        if let Some(rest) = line.strip_prefix(b"%begin ") {
            // %begin <time> <number> <flags>
            let flags = std::str::from_utf8(rest).ok().and_then(|s| s.split(' ').nth(2)).and_then(|f| f.trim().parse::<u32>().ok()).unwrap_or(0);
            self.block = Some((flags & 1 != 0, Vec::new()));
            return None;
        }
        if let Some(rest) = line.strip_prefix(b"%output %") {
            let sp = rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
            let pane = std::str::from_utf8(&rest[..sp]).ok()?.parse().ok()?;
            let data = unescape(rest.get(sp + 1..).unwrap_or_default());
            return Some(Msg::Output { pane, data });
        }
        if line == b"%exit" || line.starts_with(b"%exit ") {
            let reason = String::from_utf8_lossy(&line[5..]).trim().to_string();
            return Some(Msg::Exit(Some(reason).filter(|r| !r.is_empty())));
        }
        if line.first() == Some(&b'%') && line.get(1).is_some_and(u8::is_ascii_lowercase) {
            let s = String::from_utf8_lossy(&line[1..]);
            let (name, args) = s.split_once(' ').unwrap_or((&s, ""));
            return Some(Msg::Notify { name: name.to_string(), args: args.to_string() });
        }
        if line.is_empty() {
            return None;
        }
        Some(Msg::Stray(line.to_vec()))
    }
}

/// `%output` data: bytes below 0x20 and backslash are sent as `\ooo` octal.
pub fn unescape(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\' && s.len() - i >= 4 && s[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((s[i + 1] - b'0') * 64 + (s[i + 2] - b'0') * 8 + (s[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// Pane rectangles of a tmux layout string, e.g. `6b8b,100x30,0,0{50x30,0,0,0,49x30,51,0,1}`.
pub fn parse_layout(s: &str) -> Option<Vec<PaneGeom>> {
    // Skip the checksum.
    let (_, body) = s.split_once(',')?;
    let mut p = LayoutParser { s: body.as_bytes(), i: 0, out: Vec::new() };
    p.node()?;
    (p.i == p.s.len()).then_some(p.out)
}

struct LayoutParser<'a> {
    s: &'a [u8],
    i: usize,
    out: Vec<PaneGeom>,
}

impl LayoutParser<'_> {
    fn num(&mut self) -> Option<u32> {
        let start = self.i;
        while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
            self.i += 1;
        }
        std::str::from_utf8(&self.s[start..self.i]).ok()?.parse().ok()
    }

    fn eat(&mut self, c: u8) -> Option<()> {
        if self.s.get(self.i) != Some(&c) {
            return None;
        }
        self.i += 1;
        Some(())
    }

    fn node(&mut self) -> Option<()> {
        let w = self.num()? as u16;
        self.eat(b'x')?;
        let h = self.num()? as u16;
        self.eat(b',')?;
        let x = self.num()? as u16;
        self.eat(b',')?;
        let y = self.num()? as u16;
        match self.s.get(self.i) {
            Some(b',') => {
                self.i += 1;
                let id = self.num()?;
                self.out.push(PaneGeom { id, x, y, w, h });
            }
            Some(&open @ (b'{' | b'[')) => {
                let close = if open == b'{' { b'}' } else { b']' };
                self.i += 1;
                loop {
                    self.node()?;
                    if self.eat(close).is_some() {
                        break;
                    }
                    self.eat(b',')?;
                }
            }
            _ => return None,
        }
        Some(())
    }
}

/// tmux command-language quoting (single quotes, like sh).
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Raw bytes to a pane (`send-keys -H` writes them unchanged), split into reasonably short lines.
pub fn cmd_send_bytes(pane: u32, bytes: &[u8]) -> Vec<String> {
    bytes
        .chunks(256)
        .map(|chunk| {
            let mut c = format!("send-keys -t %{pane} -H");
            for b in chunk {
                c.push_str(&format!(" {b:02x}"));
            }
            c
        })
        .collect()
}

/// Format for `list-windows`: id, index, name, active, visible layout, active pane.
pub const LIST_WINDOWS: &str = "list-windows -F '#{window_id}\t#{window_index}\t#{window_active}\t#{window_visible_layout}\t#{pane_id}\t#{window_name}'";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: u32,
    pub index: u32,
    pub active: bool,
    pub layout: Vec<PaneGeom>,
    pub active_pane: u32,
    pub name: String,
}

pub fn parse_windows(lines: &[Vec<u8>]) -> Vec<WindowInfo> {
    let mut v = Vec::new();
    for l in lines {
        let l = String::from_utf8_lossy(l);
        let f: Vec<&str> = l.splitn(6, '\t').collect();
        if f.len() < 6 {
            continue;
        }
        let (Some(id), Ok(index), Some(layout), Some(active_pane)) = (parse_id(f[0], '@'), f[1].parse(), parse_layout(f[3]), parse_id(f[4], '%')) else { continue };
        v.push(WindowInfo { id, index, active: f[2] == "1", layout, active_pane, name: f[5].to_string() });
    }
    v
}

/// `@12` / `%3` / `$0` ➡ 12 / 3 / 0.
pub fn parse_id(s: &str, sigil: char) -> Option<u32> {
    s.trim().strip_prefix(sigil)?.parse().ok()
}

/// Format for `display -p`: what a fresh emulator needs to match a pane (see [`PaneState`]).
pub fn cmd_pane_state(pane: u32) -> String {
    format!(
        "display -p -t %{pane} '#{{cursor_x}},#{{cursor_y}},#{{alternate_on}},#{{cursor_flag}},#{{keypad_cursor_flag}},#{{scroll_region_upper}},#{{scroll_region_lower}},#{{mouse_standard_flag}},#{{mouse_button_flag}},#{{mouse_all_flag}},#{{mouse_sgr_flag}},#{{pane_height}}'"
    )
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaneState {
    pub cx: u16,
    pub cy: u16,
    pub alternate: bool,
    pub cursor_visible: bool,
    pub app_cursor: bool,
    pub scroll_top: u16,
    pub scroll_bottom: u16,
    pub mouse_standard: bool,
    pub mouse_button: bool,
    pub mouse_all: bool,
    pub mouse_sgr: bool,
    pub height: u16,
}

impl PaneState {
    pub fn parse(lines: &[Vec<u8>]) -> Option<Self> {
        let l = String::from_utf8_lossy(lines.first()?);
        let n: Vec<u16> = l.trim().split(',').map(|v| v.parse().unwrap_or(0)).collect();
        if n.len() < 12 {
            return None;
        }
        Some(Self {
            cx: n[0],
            cy: n[1],
            alternate: n[2] != 0,
            cursor_visible: n[3] != 0,
            app_cursor: n[4] != 0,
            scroll_top: n[5],
            scroll_bottom: n[6],
            mouse_standard: n[7] != 0,
            mouse_button: n[8] != 0,
            mouse_all: n[9] != 0,
            mouse_sgr: n[10] != 0,
            height: n[11],
        })
    }

    /// Capture command matching this state: the alternate screen has no history worth keeping.
    pub fn capture_cmd(&self, pane: u32, history: u32) -> String {
        if self.alternate {
            format!("capture-pane -p -e -t %{pane}")
        } else {
            format!("capture-pane -p -e -t %{pane} -S -{history}")
        }
    }

    /// Bytes that rebuild the pane in a fresh emulator from `capture-pane -p -e` lines.
    pub fn replay(&self, lines: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x1b[0m\x1b[H\x1b[2J");
        if self.alternate {
            out.extend_from_slice(b"\x1b[?1049h\x1b[H\x1b[2J");
        }
        // History lines, then exactly one line per screen row (blank rows included): after feeding them
        // all, the screen shows the last `height` lines and the cursor position is screen-relative.
        for (i, l) in lines.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(l);
            out.extend_from_slice(b"\x1b[0m");
        }
        if self.scroll_bottom > 0 && (self.scroll_top > 0 || self.scroll_bottom + 1 < self.height) {
            out.extend_from_slice(format!("\x1b[{};{}r", self.scroll_top + 1, self.scroll_bottom + 1).as_bytes());
        }
        out.extend_from_slice(format!("\x1b[{};{}H", self.cy + 1, self.cx + 1).as_bytes());
        let flag = |out: &mut Vec<u8>, on: bool, mode: &str| out.extend_from_slice(format!("\x1b[?{mode}{}", if on { 'h' } else { 'l' }).as_bytes());
        flag(&mut out, self.cursor_visible, "25");
        flag(&mut out, self.app_cursor, "1");
        flag(&mut out, self.mouse_standard, "1000");
        flag(&mut out, self.mouse_button, "1002");
        flag(&mut out, self.mouse_all, "1003");
        flag(&mut out, self.mouse_sgr, "1006");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream() {
        let mut p = Parser::new();
        let mut msgs = p.feed(b"%begin 1 2 0\n%end 1 2 0\n%window-add @0\n%output %0 a\\015\\012\\134b\xc3\xa9\n%begin 1 3 1\nline one\n%end");
        msgs.extend(p.feed(b" 1 3 1\n%begin 1 4 1\nbad\n%error 1 4 1\nsh: tmux: not found\n%exit\n"));
        assert_eq!(
            msgs,
            vec![
                Msg::Reply { ok: true, ours: false, lines: vec![] },
                Msg::Notify { name: "window-add".into(), args: "@0".into() },
                Msg::Output { pane: 0, data: b"a\r\n\\b\xc3\xa9".to_vec() },
                Msg::Reply { ok: true, ours: true, lines: vec![b"line one".to_vec()] },
                Msg::Reply { ok: false, ours: true, lines: vec![b"bad".to_vec()] },
                Msg::Stray(b"sh: tmux: not found".to_vec()),
                Msg::Exit(None),
            ]
        );
    }

    #[test]
    fn output_lines_starting_with_percent_inside_block() {
        let mut p = Parser::new();
        let m = p.feed(b"%begin 1 1 1\n%output %0 x\n%end 1 1 1\n");
        assert_eq!(m, vec![Msg::Reply { ok: true, ours: true, lines: vec![b"%output %0 x".to_vec()] }]);
    }

    #[test]
    fn layouts() {
        assert_eq!(parse_layout("a87d,100x30,0,0,0").unwrap(), vec![PaneGeom { id: 0, x: 0, y: 0, w: 100, h: 30 }]);
        let v = parse_layout("bb62,159x48,0,0{79x48,0,0,1,79x48,80,0[79x24,80,0,2,79x23,80,25,3]}").unwrap();
        assert_eq!(v.iter().map(|g| g.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(v[2], PaneGeom { id: 3, x: 80, y: 25, w: 79, h: 23 });
        assert!(parse_layout("zz,1x1,0,0{").is_none());
    }

    #[test]
    fn windows() {
        let w = parse_windows(&[b"@3\t1\t1\t6b8b,100x30,0,0{50x30,0,0,0,49x30,51,0,1}\t%1\tmy\twin".to_vec()]);
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].id, w[0].index, w[0].active, w[0].active_pane, w[0].name.as_str()), (3, 1, true, 1, "my\twin"));
        assert_eq!(w[0].layout.len(), 2);
    }

    #[test]
    fn send_bytes() {
        assert_eq!(cmd_send_bytes(4, b"\x1b[A\xc3\xa9"), vec!["send-keys -t %4 -H 1b 5b 41 c3 a9".to_string()]);
        assert_eq!(cmd_send_bytes(1, &[b'a'; 300]).len(), 2);
    }

    #[test]
    fn pane_state() {
        let s = PaneState::parse(&[b"0,25,0,1,0,0,29,0,0,0,0,30".to_vec()]).unwrap();
        assert_eq!((s.cx, s.cy, s.alternate, s.cursor_visible, s.height), (0, 25, false, true, 30));
        let r = String::from_utf8(s.replay(&[b"a".to_vec(), b"b".to_vec()])).unwrap();
        assert!(r.contains("a\x1b[0m\r\nb") && r.contains("\x1b[26;1H") && !r.contains('r'));
    }
}
