use std::io;

use super::terminal::TerminalGuard;

const MAX_CSI_LEN: usize = 64;
const ESC_DISAMBIGUATE_MS: i32 = 15;
const SEQ_WAIT_MS: i32 = 50;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyEvent {
    Char(char),
    Ctrl(char),
    Alt(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    ShiftUp,
    ShiftDown,
    Home,
    End,
    PageUp,
    PageDown,
    MouseClick { col: usize, row: usize },
    MouseWheelUp { col: usize, row: usize },
    MouseWheelDown { col: usize, row: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParseStep {
    Event(KeyEvent),
    Consumed,
    Incomplete,
}

#[derive(Default)]
pub struct InputParser {
    buf: Vec<u8>,
    needs_more: bool,
}

impl InputParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
            needs_more: false,
        }
    }

    /// True when the buffer has bytes that can be decoded immediately without reading more.
    pub fn has_ready_bytes(&self) -> bool {
        !self.buf.is_empty() && !self.needs_more
    }

    pub fn read_more(&mut self, term: &TerminalGuard) -> io::Result<usize> {
        let mut tmp = [0u8; 256];
        let n = term.read_bytes(&mut tmp)?;
        if n > 0 {
            self.buf.extend_from_slice(&tmp[..n]);
            self.needs_more = false;
        }
        Ok(n)
    }

    /// Pop the next decoded key event.
    ///
    /// Incomplete multi-byte UTF-8, CSI, and SS3 sequences are preserved across
    /// fragmented reads instead of being dropped or misinterpreted as `Esc`.
    pub fn next_event(&mut self, term: &TerminalGuard) -> io::Result<Option<KeyEvent>> {
        loop {
            if self.buf.is_empty() {
                self.needs_more = false;
                return Ok(None);
            }

            match self.try_parse_one(false) {
                ParseStep::Event(ev) => {
                    self.needs_more = false;
                    return Ok(Some(ev));
                }
                ParseStep::Consumed => continue,
                ParseStep::Incomplete => {
                    let is_lone_esc = self.buf.len() == 1 && self.buf[0] == 0x1b;
                    let wait_ms = if is_lone_esc {
                        ESC_DISAMBIGUATE_MS
                    } else {
                        SEQ_WAIT_MS
                    };

                    if term.poll_readable(wait_ms)? {
                        let n = self.read_more(term)?;
                        if n > 0 {
                            continue;
                        }
                        // EOF reached while waiting for continuation bytes.
                        if is_lone_esc {
                            self.buf.remove(0);
                            self.needs_more = false;
                            return Ok(Some(KeyEvent::Esc));
                        }
                        self.buf.clear();
                        self.needs_more = false;
                        return Ok(None);
                    }

                    if is_lone_esc {
                        // Standalone Escape press after disambiguation window.
                        self.buf.remove(0);
                        self.needs_more = false;
                        return Ok(Some(KeyEvent::Esc));
                    }

                    // Keep the incomplete multi-byte prefix intact so even a slow
                    // follow-up chunk can complete it on the next poll cycle.
                    self.needs_more = true;
                    return Ok(None);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn parse_slice(bytes: &[u8]) -> Vec<KeyEvent> {
        let mut parser = Self::new();
        parser.push_bytes(bytes);
        parser.drain_all_complete(true)
    }

    #[cfg(test)]
    fn push_bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        self.needs_more = false;
    }

    #[cfg(test)]
    fn drain_all_complete(&mut self, flush_lone_esc: bool) -> Vec<KeyEvent> {
        let mut events = Vec::new();
        while !self.buf.is_empty() {
            match self.try_parse_one(flush_lone_esc) {
                ParseStep::Event(ev) => events.push(ev),
                ParseStep::Consumed => continue,
                ParseStep::Incomplete => {
                    self.needs_more = true;
                    break;
                }
            }
        }
        events
    }

    fn try_parse_one(&mut self, flush_lone_esc: bool) -> ParseStep {
        if self.buf.is_empty() {
            return ParseStep::Incomplete;
        }
        let b = self.buf[0];
        match b {
            0x1b => self.parse_escape(flush_lone_esc),
            b'\r' => {
                self.buf.remove(0);
                ParseStep::Event(KeyEvent::Enter)
            }
            b'\t' => {
                self.buf.remove(0);
                ParseStep::Event(KeyEvent::Tab)
            }
            0x7f | 0x08 => {
                self.buf.remove(0);
                ParseStep::Event(KeyEvent::Backspace)
            }
            0x1f => {
                // Ctrl-/ or Ctrl-_
                self.buf.remove(0);
                ParseStep::Event(KeyEvent::Ctrl('/'))
            }
            0x01..=0x1a => {
                self.buf.remove(0);
                let ch = (b - 1 + b'a') as char;
                ParseStep::Event(KeyEvent::Ctrl(ch))
            }
            0x00 => {
                self.buf.remove(0);
                ParseStep::Event(KeyEvent::Ctrl(' '))
            }
            0x20..=0x7e => {
                self.buf.remove(0);
                ParseStep::Event(KeyEvent::Char(b as char))
            }
            0x80..=0xff => self.parse_utf8(),
            _ => {
                self.buf.remove(0);
                ParseStep::Consumed
            }
        }
    }

    fn parse_utf8(&mut self) -> ParseStep {
        let width = utf8_width(self.buf[0]);
        if width == 0 {
            self.buf.remove(0);
            return ParseStep::Consumed;
        }
        let available = self.buf.len().min(width);
        // Validate any continuation bytes already received; drop bad lead byte early
        // if a non-continuation byte follows so subsequent valid ASCII is preserved.
        for &byte in &self.buf[1..available] {
            if (byte & 0xc0) != 0x80 {
                self.buf.remove(0);
                return ParseStep::Consumed;
            }
        }
        if self.buf.len() < width {
            return ParseStep::Incomplete;
        }
        let chunk: Vec<u8> = self.buf.drain(..width).collect();
        match std::str::from_utf8(&chunk)
            .ok()
            .and_then(|s| s.chars().next())
        {
            Some(ch) => ParseStep::Event(KeyEvent::Char(ch)),
            None => ParseStep::Consumed,
        }
    }

    fn parse_escape(&mut self, flush_lone_esc: bool) -> ParseStep {
        if self.buf.len() == 1 {
            if flush_lone_esc {
                self.buf.remove(0);
                return ParseStep::Event(KeyEvent::Esc);
            }
            return ParseStep::Incomplete;
        }

        match self.buf[1] {
            b'[' => self.parse_csi(),
            b'O' => self.parse_ss3(),
            0x1b => {
                self.buf.remove(0);
                ParseStep::Event(KeyEvent::Esc)
            }
            other if (0x20..=0x7e).contains(&other) => {
                self.buf.drain(..2);
                ParseStep::Event(KeyEvent::Alt((other as char).to_ascii_lowercase()))
            }
            _ => {
                self.buf.remove(0);
                ParseStep::Event(KeyEvent::Esc)
            }
        }
    }

    fn parse_ss3(&mut self) -> ParseStep {
        if self.buf.len() < 3 {
            return ParseStep::Incomplete;
        }
        let code = self.buf[2];
        if !(0x20..=0x7e).contains(&code) {
            // Abort broken SS3 without consuming the control byte (e.g. Esc / Ctrl-C).
            self.buf.drain(..2);
            return ParseStep::Consumed;
        }
        self.buf.drain(..3);
        match code {
            b'A' => ParseStep::Event(KeyEvent::Up),
            b'B' => ParseStep::Event(KeyEvent::Down),
            b'C' => ParseStep::Event(KeyEvent::Right),
            b'D' => ParseStep::Event(KeyEvent::Left),
            b'H' => ParseStep::Event(KeyEvent::Home),
            b'F' => ParseStep::Event(KeyEvent::End),
            _ => ParseStep::Consumed,
        }
    }

    fn parse_csi(&mut self) -> ParseStep {
        // CSI format: ESC '[' (0x20..=0x3f)* (0x40..=0x7e)
        let mut end = 2;
        while end < self.buf.len() {
            let byte = self.buf[end];
            if (0x40..=0x7e).contains(&byte) {
                break;
            }
            if !(0x20..=0x3f).contains(&byte) {
                // Unexpected control/non-CSI byte (e.g., user pressed Esc or Ctrl-C
                // after a broken prefix): drop the broken prefix up to `end`, keeping
                // the new byte intact for the next parse step.
                self.buf.drain(..end);
                return ParseStep::Consumed;
            }
            end += 1;
            if end >= MAX_CSI_LEN {
                self.buf.drain(..end);
                return ParseStep::Consumed;
            }
        }

        if end >= self.buf.len() {
            return ParseStep::Incomplete;
        }

        let final_byte = self.buf[end];
        let params: Vec<u8> = self.buf[2..end].to_vec();
        self.buf.drain(..=end);

        // SGR mouse: ESC [ < btn ; col ; row M/m
        if params.first() == Some(&b'<') {
            return match parse_sgr_mouse(&params[1..], final_byte) {
                Some(ev) => ParseStep::Event(ev),
                None => ParseStep::Consumed,
            };
        }

        let param_str = std::str::from_utf8(&params).unwrap_or("");
        let ev = match final_byte {
            b'A' => {
                if param_str == "1;2" {
                    Some(KeyEvent::ShiftUp)
                } else {
                    Some(KeyEvent::Up)
                }
            }
            b'B' => {
                if param_str == "1;2" {
                    Some(KeyEvent::ShiftDown)
                } else {
                    Some(KeyEvent::Down)
                }
            }
            b'C' => Some(KeyEvent::Right),
            b'D' => Some(KeyEvent::Left),
            b'H' => Some(KeyEvent::Home),
            b'F' => Some(KeyEvent::End),
            b'Z' => Some(KeyEvent::BackTab),
            b'~' => match param_str.split(';').next().unwrap_or("") {
                "1" | "7" => Some(KeyEvent::Home),
                "3" => Some(KeyEvent::Delete),
                "4" | "8" => Some(KeyEvent::End),
                "5" => Some(KeyEvent::PageUp),
                "6" => Some(KeyEvent::PageDown),
                _ => None,
            },
            _ => None,
        };
        match ev {
            Some(ev) => ParseStep::Event(ev),
            None => ParseStep::Consumed,
        }
    }
}

fn parse_sgr_mouse(params: &[u8], final_byte: u8) -> Option<KeyEvent> {
    if final_byte != b'M' {
        // Ignore button release ('m')
        return None;
    }
    let text = std::str::from_utf8(params).ok()?;
    let mut parts = text.split(';');
    let btn: u16 = parts.next()?.parse().ok()?;
    let col: usize = parts.next()?.parse::<usize>().ok()?.saturating_sub(1);
    let row: usize = parts.next()?.parse::<usize>().ok()?.saturating_sub(1);
    match btn {
        0 => Some(KeyEvent::MouseClick { col, row }),
        64 => Some(KeyEvent::MouseWheelUp { col, row }),
        65 => Some(KeyEvent::MouseWheelDown { col, row }),
        _ => None,
    }
}

fn utf8_width(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::{InputParser, KeyEvent};

    #[test]
    fn parses_arrows_ctrl_alt_utf8_and_mouse() {
        assert_eq!(
            InputParser::parse_slice(b"\x1b[A\x1b[B\x1b[1;2A\x1b[Z\x1b[5~\x1b[6~"),
            vec![
                KeyEvent::Up,
                KeyEvent::Down,
                KeyEvent::ShiftUp,
                KeyEvent::BackTab,
                KeyEvent::PageUp,
                KeyEvent::PageDown,
            ]
        );
        assert_eq!(
            InputParser::parse_slice(b"\x0a\x0b\x0d\x19\x13\x10\x1f\x1bj\x1b"),
            vec![
                KeyEvent::Ctrl('j'),
                KeyEvent::Ctrl('k'),
                KeyEvent::Enter,
                KeyEvent::Ctrl('y'),
                KeyEvent::Ctrl('s'),
                KeyEvent::Ctrl('p'),
                KeyEvent::Ctrl('/'),
                KeyEvent::Alt('j'),
                KeyEvent::Esc,
            ]
        );
        assert_eq!(
            InputParser::parse_slice("中文\r".as_bytes()),
            vec![KeyEvent::Char('中'), KeyEvent::Char('文'), KeyEvent::Enter]
        );
        assert_eq!(
            InputParser::parse_slice(b"\x1b[<0;12;5M\x1b[<0;12;5m\x1b[<64;40;10M\x1b[<65;40;10M"),
            vec![
                KeyEvent::MouseClick { col: 11, row: 4 },
                KeyEvent::MouseWheelUp { col: 39, row: 9 },
                KeyEvent::MouseWheelDown { col: 39, row: 9 },
            ]
        );
    }

    #[test]
    fn reassembles_fragmented_csi_ss3_and_utf8_sequences() {
        let mut parser = InputParser::new();

        // Fragmented ESC [ + B must NOT emit Esc; must decode as Down.
        parser.push_bytes(b"\x1b[");
        assert_eq!(parser.drain_all_complete(false), vec![]);
        assert!(!parser.has_ready_bytes());
        parser.push_bytes(b"B");
        assert_eq!(parser.drain_all_complete(false), vec![KeyEvent::Down]);

        // Fragmented byte-by-byte ESC + [ + 1;2 + A -> ShiftUp.
        for chunk in [&b"\x1b"[..], &b"["[..], &b"1;"[..], &b"2"[..]] {
            parser.push_bytes(chunk);
            assert_eq!(parser.drain_all_complete(false), vec![]);
        }
        parser.push_bytes(b"A");
        assert_eq!(parser.drain_all_complete(false), vec![KeyEvent::ShiftUp]);

        // Fragmented SS3: ESC O + H -> Home.
        parser.push_bytes(b"\x1bO");
        assert_eq!(parser.drain_all_complete(false), vec![]);
        parser.push_bytes(b"H");
        assert_eq!(parser.drain_all_complete(false), vec![KeyEvent::Home]);

        // Fragmented 3-byte UTF-8 ('中' = E4 B8 AD) across three reads.
        let bytes = "中".as_bytes();
        parser.push_bytes(&bytes[..1]);
        assert_eq!(parser.drain_all_complete(false), vec![]);
        parser.push_bytes(&bytes[1..2]);
        assert_eq!(parser.drain_all_complete(false), vec![]);
        parser.push_bytes(&bytes[2..]);
        assert_eq!(parser.drain_all_complete(false), vec![KeyEvent::Char('中')]);
    }

    #[test]
    fn recovers_cleanly_from_broken_csi_or_invalid_utf8_followed_by_control_key() {
        let mut parser = InputParser::new();

        // Truncated CSI followed by Ctrl-C drops broken prefix and delivers Ctrl-C.
        parser.push_bytes(b"\x1b[1;\x03");
        assert_eq!(parser.drain_all_complete(false), vec![KeyEvent::Ctrl('c')]);

        // Truncated UTF-8 lead byte followed by ASCII 'a' drops bad lead and keeps 'a'.
        parser.push_bytes(&[0xe4, b'a']);
        assert_eq!(parser.drain_all_complete(false), vec![KeyEvent::Char('a')]);
    }
}
