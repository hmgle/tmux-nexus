use std::io;

use super::terminal::TerminalGuard;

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

#[derive(Default)]
pub struct InputParser {
    buf: Vec<u8>,
}

impl InputParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
        }
    }

    pub fn has_buffered(&self) -> bool {
        !self.buf.is_empty()
    }

    pub fn read_more(&mut self, term: &TerminalGuard) -> io::Result<usize> {
        let mut tmp = [0u8; 256];
        let n = term.read_bytes(&mut tmp)?;
        if n > 0 {
            self.buf.extend_from_slice(&tmp[..n]);
        }
        Ok(n)
    }

    /// Pop the next decoded key event. If a trailing lone ESC is at the end of
    /// the buffer, waits briefly (15 ms) to disambiguate ESC vs escape sequence.
    pub fn next_event(&mut self, term: &TerminalGuard) -> io::Result<Option<KeyEvent>> {
        if self.buf.is_empty() {
            return Ok(None);
        }

        if self.buf[0] == 0x1b && self.buf.len() == 1 && term.poll_readable(15)? {
            let _ = self.read_more(term)?;
        }

        Ok(self.parse_one())
    }

    #[cfg(test)]
    pub fn parse_slice(bytes: &[u8]) -> Vec<KeyEvent> {
        let mut parser = Self {
            buf: bytes.to_vec(),
        };
        let mut events = Vec::new();
        while !parser.buf.is_empty() {
            if let Some(ev) = parser.parse_one() {
                events.push(ev);
            }
        }
        events
    }

    fn parse_one(&mut self) -> Option<KeyEvent> {
        if self.buf.is_empty() {
            return None;
        }
        let b = self.buf[0];
        match b {
            0x1b => self.parse_escape(),
            b'\r' | b'\n' => {
                self.buf.remove(0);
                Some(KeyEvent::Enter)
            }
            b'\t' => {
                self.buf.remove(0);
                Some(KeyEvent::Tab)
            }
            0x7f | 0x08 => {
                self.buf.remove(0);
                Some(KeyEvent::Backspace)
            }
            0x1f => {
                // Ctrl-/ or Ctrl-_
                self.buf.remove(0);
                Some(KeyEvent::Ctrl('/'))
            }
            0x01..=0x1a => {
                self.buf.remove(0);
                let ch = (b - 1 + b'a') as char;
                Some(KeyEvent::Ctrl(ch))
            }
            0x00 => {
                self.buf.remove(0);
                Some(KeyEvent::Ctrl(' '))
            }
            0x20..=0x7e => {
                self.buf.remove(0);
                Some(KeyEvent::Char(b as char))
            }
            0x80..=0xff => self.parse_utf8(),
            _ => {
                self.buf.remove(0);
                None
            }
        }
    }

    fn parse_utf8(&mut self) -> Option<KeyEvent> {
        let width = utf8_width(self.buf[0]);
        if width == 0 || self.buf.len() < width {
            // Invalid leading byte or incomplete sequence; drop 1 byte to stay live.
            self.buf.remove(0);
            return None;
        }
        let chunk: Vec<u8> = self.buf.drain(..width).collect();
        std::str::from_utf8(&chunk)
            .ok()
            .and_then(|s| s.chars().next())
            .map(KeyEvent::Char)
    }

    fn parse_escape(&mut self) -> Option<KeyEvent> {
        if self.buf.len() == 1 {
            self.buf.remove(0);
            return Some(KeyEvent::Esc);
        }

        match self.buf[1] {
            b'[' => self.parse_csi(),
            b'O' => self.parse_ss3(),
            0x1b => {
                self.buf.remove(0);
                Some(KeyEvent::Esc)
            }
            other if (0x20..=0x7e).contains(&other) => {
                self.buf.drain(..2);
                Some(KeyEvent::Alt((other as char).to_ascii_lowercase()))
            }
            _ => {
                self.buf.remove(0);
                Some(KeyEvent::Esc)
            }
        }
    }

    fn parse_ss3(&mut self) -> Option<KeyEvent> {
        if self.buf.len() < 3 {
            self.buf.clear();
            return Some(KeyEvent::Esc);
        }
        let code = self.buf[2];
        self.buf.drain(..3);
        match code {
            b'A' => Some(KeyEvent::Up),
            b'B' => Some(KeyEvent::Down),
            b'C' => Some(KeyEvent::Right),
            b'D' => Some(KeyEvent::Left),
            b'H' => Some(KeyEvent::Home),
            b'F' => Some(KeyEvent::End),
            _ => None,
        }
    }

    fn parse_csi(&mut self) -> Option<KeyEvent> {
        // Find CSI final byte in 0x40..=0x7e
        let mut end = 2;
        while end < self.buf.len() && !(0x40..=0x7e).contains(&self.buf[end]) {
            end += 1;
        }
        if end >= self.buf.len() {
            // Incomplete sequence; drop ESC and '['
            self.buf.clear();
            return Some(KeyEvent::Esc);
        }
        let final_byte = self.buf[end];
        let params: Vec<u8> = self.buf[2..end].to_vec();
        self.buf.drain(..=end);

        // SGR mouse: ESC [ < btn ; col ; row M/m
        if params.first() == Some(&b'<') {
            return parse_sgr_mouse(&params[1..], final_byte);
        }

        let param_str = std::str::from_utf8(&params).unwrap_or("");
        match final_byte {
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
            InputParser::parse_slice(b"\x19\x13\x10\x1f\x1bj\x1b"),
            vec![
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
}
