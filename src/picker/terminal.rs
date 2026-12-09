use std::{
    fmt::Write as _,
    io::{self, Write},
    os::fd::{AsRawFd, RawFd},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result};

static RESIZED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigwinch(_: libc::c_int) {
    RESIZED.store(true, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TermSize {
    pub cols: usize,
    pub rows: usize,
}

pub struct TerminalGuard {
    in_fd: RawFd,
    out_fd: RawFd,
    original: Option<libc::termios>,
    prev_sigwinch: Option<libc::sigaction>,
    active: bool,
    screen_entered: bool,
}

impl TerminalGuard {
    pub fn enter() -> Result<Self> {
        let in_fd = io::stdin().as_raw_fd();
        let out_fd = io::stdout().as_raw_fd();
        let is_tty = unsafe { libc::isatty(in_fd) == 1 };
        let original = if is_tty {
            let orig = termios_for_fd(in_fd)?;
            let mut raw = orig;
            unsafe { libc::cfmakeraw(&mut raw) };
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            set_termios(in_fd, &raw)?;
            Some(orig)
        } else {
            None
        };

        let prev_sigwinch = install_sigwinch();
        RESIZED.store(false, Ordering::Relaxed);

        Ok(Self {
            in_fd,
            out_fd,
            original,
            prev_sigwinch,
            active: true,
            screen_entered: false,
        })
    }

    pub fn size(&self) -> TermSize {
        for fd in [self.out_fd, self.in_fd] {
            let mut ws = std::mem::MaybeUninit::<libc::winsize>::zeroed();
            let status = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, ws.as_mut_ptr()) };
            if status == 0 {
                let ws = unsafe { ws.assume_init() };
                if ws.ws_col > 0 && ws.ws_row > 0 {
                    return TermSize {
                        cols: usize::from(ws.ws_col),
                        rows: usize::from(ws.ws_row),
                    };
                }
            }
        }
        TermSize { cols: 80, rows: 24 }
    }

    pub fn take_resized(&self) -> bool {
        RESIZED.swap(false, Ordering::Relaxed)
    }

    /// Wait for input readiness with a timeout in milliseconds (-1 for infinite).
    pub fn poll_readable(&self, timeout_ms: i32) -> io::Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.in_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err);
        }
        Ok(ready > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0)
    }

    pub fn read_bytes(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.in_fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(0);
            }
            return Err(err);
        }
        Ok(n as usize)
    }

    pub fn write_frame(&mut self, frame: &str, cursor_pos: Option<(usize, usize)>) -> Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(b"\x1b[?2026h")?;
        if !self.screen_entered {
            out.write_all(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?25l\x1b[2J")?;
            self.screen_entered = true;
        } else {
            out.write_all(b"\x1b[?25l")?;
        }
        out.write_all(frame.as_bytes())?;
        if let Some((row, col)) = cursor_pos {
            let mut cursor = String::with_capacity(24);
            let _ = write!(cursor, "\x1b[{};{}H\x1b[?25h", row + 1, col + 1);
            out.write_all(cursor.as_bytes())?;
        }
        out.write_all(b"\x1b[?2026l")?;
        out.flush()?;
        Ok(())
    }

    fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(bytes)?;
        out.flush()?;
        Ok(())
    }

    pub fn leave(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if self.screen_entered {
            let _ = self.write_raw(b"\x1b[0m\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l");
            self.screen_entered = false;
        }
        if let Some(orig) = self.original.take() {
            let _ = set_termios(self.in_fd, &orig);
        }
        if let Some(prev) = self.prev_sigwinch.take() {
            unsafe {
                libc::sigaction(libc::SIGWINCH, &prev, std::ptr::null_mut());
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.leave();
    }
}

pub fn stdin_is_tty() -> bool {
    unsafe { libc::isatty(io::stdin().as_raw_fd()) == 1 }
}

fn install_sigwinch() -> Option<libc::sigaction> {
    let mut new_action: libc::sigaction = unsafe { std::mem::zeroed() };
    new_action.sa_sigaction = handle_sigwinch as *const () as usize;
    unsafe { libc::sigemptyset(&mut new_action.sa_mask) };
    new_action.sa_flags = 0;
    let mut old_action: libc::sigaction = unsafe { std::mem::zeroed() };
    let res = unsafe { libc::sigaction(libc::SIGWINCH, &new_action, &mut old_action) };
    (res == 0).then_some(old_action)
}

fn termios_for_fd(fd: RawFd) -> Result<libc::termios> {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    let status = unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) };
    if status != 0 {
        return Err(io::Error::last_os_error()).context("failed to read terminal mode");
    }
    Ok(unsafe { termios.assume_init() })
}

fn set_termios(fd: RawFd, termios: &libc::termios) -> Result<()> {
    let status = unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, termios) };
    if status != 0 {
        return Err(io::Error::last_os_error()).context("failed to set terminal mode");
    }
    Ok(())
}
