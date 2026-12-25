//! Raw terminal input for the classic CLI: raw mode, bracketed paste and a
//! key parser that turns stdin bytes into `input::Key` events.

use std::io::IsTerminal;

use tokio::sync::mpsc;

use super::input::InputEvent;

pub fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Spawns the blocking line reader used when stdin is a pipe or file.
pub fn spawn_line_reader() -> mpsc::UnboundedReceiver<InputEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if tx.send(InputEvent::Line(line)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = tx.send(InputEvent::Eof);
                    break;
                }
                Err(_) => {
                    let _ = tx.send(InputEvent::Eof);
                    break;
                }
            }
        }
    });
    rx
}

#[cfg(not(unix))]
pub struct RawMode;

#[cfg(not(unix))]
impl RawMode {
    pub fn enter() -> Option<Self> {
        None
    }
}

#[cfg(not(unix))]
pub fn spawn_key_reader() -> mpsc::UnboundedReceiver<InputEvent> {
    spawn_line_reader()
}

#[cfg(not(unix))]
pub fn terminal_cols() -> usize {
    80
}

#[cfg(unix)]
mod unix {
    use std::collections::VecDeque;
    use std::io::{IsTerminal, Write};
    use std::thread;

    use tokio::sync::mpsc;

    use super::super::input::{InputEvent, Key};

    pub struct RawMode {
        original: libc::termios,
    }

    impl RawMode {
        pub fn enter() -> Option<Self> {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return None;
            }
            unsafe {
                let mut original: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                    return None;
                }
                let mut raw = original;
                raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
                raw.c_iflag &= !(libc::IGNBRK
                    | libc::BRKINT
                    | libc::PARMRK
                    | libc::ISTRIP
                    | libc::INLCR
                    | libc::IGNCR
                    | libc::ICRNL
                    | libc::IXON
                    | libc::INPCK);
                raw.c_cc[libc::VMIN] = 1;
                raw.c_cc[libc::VTIME] = 0;
                if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                    return None;
                }
                let mut out = std::io::stdout();
                let _ = out.write_all(b"\x1b[?2004h");
                let _ = out.flush();
                Some(Self { original })
            }
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            let mut out = std::io::stdout();
            let _ = out.write_all(b"\x1b[?2004l\x1b[?25h\r\n");
            let _ = out.flush();
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
            }
        }
    }

    pub fn terminal_cols() -> usize {
        unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) == 0 && size.ws_col > 0
            {
                size.ws_col as usize
            } else {
                80
            }
        }
    }

    struct ByteReader {
        fd: libc::c_int,
        buf: VecDeque<u8>,
    }

    impl ByteReader {
        fn new() -> Self {
            Self {
                fd: libc::STDIN_FILENO,
                buf: VecDeque::new(),
            }
        }

        fn fill(&mut self) -> bool {
            let mut tmp = [0u8; 1024];
            loop {
                let n = unsafe {
                    libc::read(self.fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
                };
                if n > 0 {
                    self.buf.extend(&tmp[..n as usize]);
                    return true;
                }
                if n == 0 {
                    return false;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return false;
            }
        }

        fn next_blocking(&mut self) -> Option<u8> {
            loop {
                if let Some(byte) = self.buf.pop_front() {
                    return Some(byte);
                }
                if !self.fill() {
                    return None;
                }
            }
        }

        fn next_timeout(&mut self, millis: i32) -> Option<u8> {
            if let Some(byte) = self.buf.pop_front() {
                return Some(byte);
            }
            let mut poll = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut poll, 1, millis) };
            if ready <= 0 {
                return None;
            }
            loop {
                if let Some(byte) = self.buf.pop_front() {
                    return Some(byte);
                }
                if !self.fill() {
                    return None;
                }
            }
        }

        fn read_utf8(&mut self, first: u8) -> Option<char> {
            let len = if first & 0xE0 == 0xC0 {
                2
            } else if first & 0xF0 == 0xE0 {
                3
            } else if first & 0xF8 == 0xF0 {
                4
            } else {
                return None;
            };
            let mut bytes = vec![first];
            for _ in 1..len {
                bytes.push(self.next_blocking()?);
            }
            let text = String::from_utf8(bytes).ok()?;
            text.chars().next()
        }

        fn read_paste(&mut self) -> String {
            const END: &[u8] = b"\x1b[201~";
            const LIMIT: usize = 4 * 1024 * 1024;
            let mut bytes = Vec::new();
            let mut tail: Vec<u8> = Vec::new();
            while let Some(byte) = self.next_blocking() {
                tail.push(byte);
                if tail.len() > END.len() {
                    let old = tail.remove(0);
                    if bytes.len() < LIMIT {
                        bytes.push(old);
                    }
                }
                if tail.as_slice() == END {
                    tail.clear();
                    break;
                }
            }
            for byte in tail {
                if bytes.len() < LIMIT {
                    bytes.push(byte);
                }
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }

        fn read_escape(&mut self) -> Option<Key> {
            let Some(next) = self.next_timeout(30) else {
                return Some(Key::Esc);
            };
            match next {
                b'[' => {
                    let mut params = Vec::new();
                    let final_byte = loop {
                        let byte = self.next_blocking()?;
                        if (0x40..=0x7e).contains(&byte) {
                            break byte;
                        }
                        if params.len() > 64 {
                            return None;
                        }
                        params.push(byte);
                    };
                    let params = String::from_utf8_lossy(&params).into_owned();
                    match final_byte {
                        b'A' => Some(Key::Up),
                        b'B' => Some(Key::Down),
                        b'C' => {
                            if params.contains(';') {
                                Some(Key::WordRight)
                            } else {
                                Some(Key::Right)
                            }
                        }
                        b'D' => {
                            if params.contains(';') {
                                Some(Key::WordLeft)
                            } else {
                                Some(Key::Left)
                            }
                        }
                        b'H' => Some(Key::Home),
                        b'F' => Some(Key::End),
                        b'~' => match params.as_str() {
                            "1" | "7" => Some(Key::Home),
                            "3" => Some(Key::Delete),
                            "4" | "8" => Some(Key::End),
                            "200" => Some(Key::Paste(self.read_paste())),
                            _ => None,
                        },
                        b'u' => {
                            // Kitty keyboard protocol: Enter with Shift/Alt
                            // inserts a newline; plain Enter submits.
                            let mut parts = params.split(';');
                            match (parts.next(), parts.next()) {
                                (Some("13"), Some(modifier)) if modifier != "1" => {
                                    Some(Key::Newline)
                                }
                                (Some("13"), _) => Some(Key::Enter),
                                _ => None,
                            }
                        }
                        _ => None,
                    }
                }
                b'O' => {
                    let byte = self.next_blocking()?;
                    match byte {
                        b'A' => Some(Key::Up),
                        b'B' => Some(Key::Down),
                        b'C' => Some(Key::Right),
                        b'D' => Some(Key::Left),
                        b'H' => Some(Key::Home),
                        b'F' => Some(Key::End),
                        _ => None,
                    }
                }
                b'\r' | b'\n' => Some(Key::Newline),
                b'b' => Some(Key::WordLeft),
                b'f' => Some(Key::WordRight),
                0x7f | 0x08 => Some(Key::DeleteWordBack),
                _ => None,
            }
        }

        fn next_key(&mut self) -> Option<Key> {
            let byte = self.next_blocking()?;
            match byte {
                0x03 => Some(Key::CtrlC),
                0x04 => Some(Key::CtrlD),
                0x0c => Some(Key::CtrlL),
                0x15 => Some(Key::CtrlU),
                0x0b => Some(Key::CtrlK),
                0x17 => Some(Key::CtrlW),
                0x01 => Some(Key::CtrlA),
                0x05 => Some(Key::CtrlE),
                b'\r' | b'\n' => Some(Key::Enter),
                0x7f | 0x08 => Some(Key::Backspace),
                b'\t' => Some(Key::Tab),
                0x1b => self.read_escape(),
                0x00..=0x1f => None,
                byte if byte < 0x80 => Some(Key::Char(byte as char)),
                byte => self
                    .read_utf8(byte)
                    .map(Key::Char)
                    .or(Some(Key::Char('\u{fffd}'))),
            }
        }
    }

    pub fn spawn_key_reader() -> mpsc::UnboundedReceiver<InputEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        thread::spawn(move || {
            let mut reader = ByteReader::new();
            loop {
                match reader.next_key() {
                    Some(key) => {
                        if tx.send(InputEvent::Key(key)).is_err() {
                            break;
                        }
                    }
                    None => {
                        if reader.buf.is_empty() && !reader.fill() {
                            let _ = tx.send(InputEvent::Eof);
                            break;
                        }
                    }
                }
            }
        });
        rx
    }
}

#[cfg(unix)]
pub use unix::{RawMode, spawn_key_reader, terminal_cols};
