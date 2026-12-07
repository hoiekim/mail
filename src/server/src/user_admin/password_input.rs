//! The password a command reads: never from the command line, so it stays out
//! of the shell history and the process list. On a terminal it is typed
//! without echo, twice; otherwise it is the first line of standard input.

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;

/// What the operator typed at a prompt.
#[derive(Debug, PartialEq)]
enum Typed {
    Line(String),
    /// Ctrl-C.
    Interrupted,
}

/// What reading a new password ended in.
#[derive(Debug, PartialEq)]
pub(super) enum NewPassword {
    Entered(String),
    /// The two entries on a terminal differ.
    Mismatch,
    /// Ctrl-C at a prompt.
    Interrupted,
}

/// A new password: asked for twice on a terminal, read once from a pipe.
pub(super) fn read_new_password() -> io::Result<NewPassword> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Ok(NewPassword::Entered(first_line(&mut stdin.lock())?));
    }
    let Typed::Line(password) = prompt("Password: ")? else {
        return Ok(NewPassword::Interrupted);
    };
    let Typed::Line(again) = prompt("Repeat password: ")? else {
        return Ok(NewPassword::Interrupted);
    };
    Ok(if again == password { NewPassword::Entered(password) } else { NewPassword::Mismatch })
}

/// The first line, without waiting for the end of input: a password typed
/// into a session with no terminal (`docker exec -i`) ends at Enter too. A
/// trailing `\n` or `\r\n` is not part of it.
fn first_line(input: &mut impl BufRead) -> io::Result<String> {
    let mut bytes = Vec::new();
    input.read_until(b'\n', &mut bytes)?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Writes `label` to standard output and reads one line from the terminal
/// with echo off.
fn prompt(label: &str) -> io::Result<Typed> {
    let mut stdout = io::stdout();
    stdout.write_all(label.as_bytes())?;
    stdout.flush()?;
    let stdin = io::stdin();
    let typed = {
        let _raw = RawMode::enable(stdin.as_raw_fd())?;
        read_keys(&mut stdin.lock())?
    };
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(typed)
}

/// Reads keys up to Enter. DEL erases the last character and Ctrl-C gives
/// up; any other key, a control character included, is part of the line.
fn read_keys(input: &mut impl Read) -> io::Result<Typed> {
    let mut line = Vec::new();
    let mut key = [0u8; 1];
    loop {
        if input.read(&mut key)? == 0 {
            break;
        }
        match key[0] {
            b'\r' | b'\n' => break,
            0x03 => return Ok(Typed::Interrupted),
            0x7f => erase_last_char(&mut line),
            byte => line.push(byte),
        }
    }
    Ok(Typed::Line(String::from_utf8_lossy(&line).into_owned()))
}

/// Removes the last UTF-8 encoded character: its continuation bytes, then
/// its first byte.
fn erase_last_char(line: &mut Vec<u8>) {
    while let Some(byte) = line.pop() {
        if byte & 0xC0 != 0x80 {
            break;
        }
    }
}

/// The terminal in raw mode: no echo, no line editing and no signal keys, so
/// Ctrl-C arrives as a key. Dropping it puts the previous mode back.
struct RawMode {
    fd: i32,
    saved: libc::termios,
}

impl RawMode {
    fn enable(fd: i32) -> io::Result<RawMode> {
        // SAFETY: `termios` is plain data, filled in by `tcgetattr` before it is read.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open for the duration of the call and `saved` is a valid `termios`.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = saved;
        raw.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
        raw.c_oflag |= libc::ONLCR;
        raw.c_cflag |= libc::CS8;
        raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: as above; `raw` is a valid `termios`.
        if unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(RawMode { fd, saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: restores the settings `tcgetattr` read from the same descriptor.
        unsafe { libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.saved) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_of(input: &[u8]) -> String {
        first_line(&mut &input[..]).unwrap()
    }

    fn keys(input: &[u8]) -> Typed {
        read_keys(&mut &input[..]).unwrap()
    }

    fn typed(line: &str) -> Typed {
        Typed::Line(line.into())
    }

    #[test]
    fn a_piped_password_is_the_first_line_without_its_line_ending() {
        assert_eq!(line_of(b"long-enough\n"), "long-enough");
        assert_eq!(line_of(b"long-enough\r\n"), "long-enough");
        assert_eq!(line_of(b"long-enough\nsecond line\n"), "long-enough");
        assert_eq!(line_of(b"long-enough"), "long-enough");
        assert_eq!(line_of(b" spaces kept \n"), " spaces kept ");
        assert_eq!(line_of(b""), "");
    }

    #[test]
    fn a_carriage_return_ends_a_piped_line_only_before_a_line_feed() {
        assert_eq!(line_of(b"long-enough\r"), "long-enough\r");
        assert_eq!(line_of(b"long\renough\r\r\n"), "long\renough\r");
    }

    #[test]
    fn a_piped_password_in_invalid_utf8_reads_with_replacement_characters() {
        assert_eq!(line_of(b"p\xffssword\n"), "p\u{fffd}ssword");
    }

    #[test]
    fn a_typed_password_ends_at_enter() {
        assert_eq!(keys(b"long-enough\r"), typed("long-enough"));
        assert_eq!(keys(b"long-enough\n"), typed("long-enough"));
        assert_eq!(keys("pässwörd\r".as_bytes()), typed("pässwörd"));
        assert_eq!(keys(b"unfinished"), typed("unfinished"));
    }

    #[test]
    fn delete_erases_the_last_character_whatever_its_length() {
        assert_eq!(keys(b"passwordX\x7f\r"), typed("password"));
        assert_eq!(keys("pass😀\x7fword\r".as_bytes()), typed("password"));
        assert_eq!(keys(b"\x7f\x7fab\r"), typed("ab"));
    }

    #[test]
    fn other_control_keys_are_part_of_the_password() {
        assert_eq!(keys(b"ab\x08\x15\x04cd\r"), typed("ab\x08\x15\x04cd"));
    }

    #[test]
    fn ctrl_c_gives_up() {
        assert_eq!(keys(b"abc\x03def\r"), Typed::Interrupted);
    }
}
