use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const STATUS_OK: &str = "\x1b[92m\x1b[1mOK\x1b[0m";
pub const STATUS_ERR: &str = "\x1b[91m\x1b[1mERR\x1b[0m";
pub const STATUS_LIM: &str = "\x1b[93m\x1b[1mLIM\x1b[0m";

struct LoggerState {
    file: Option<File>,
    seen_oneshot: HashSet<String>,
}

pub struct Logger {
    debug_enabled: bool,
    state: Mutex<LoggerState>,
}

impl Logger {
    pub fn new(debug_enabled: bool, log_path: Option<&Path>) -> io::Result<Self> {
        let file = match log_path {
            Some(path) => Some(
                OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .mode(0o640)
                    .open(path)?,
            ),
            None => None,
        };
        Ok(Self {
            debug_enabled,
            state: Mutex::new(LoggerState {
                file,
                seen_oneshot: HashSet::new(),
            }),
        })
    }

    pub fn is_debug(&self) -> bool {
        self.debug_enabled
    }

    pub fn has_log_file(&self) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.file.is_some()
    }

    pub fn info(&self, msg: &str) {
        self.write_message("[I] ", msg, false, false, "\n");
    }

    pub fn notice(&self, msg: &str) {
        self.write_message("[!] ", msg, false, false, "\n");
    }

    pub fn debug(&self, msg: &str) {
        if self.debug_enabled {
            self.write_message("[D] ", msg, false, false, "\n");
        }
    }

    pub fn debug_always(&self, msg: &str) {
        self.write_message("[D] ", msg, false, false, "\n");
    }

    pub fn warn(&self, msg: &str) {
        self.write_message("[W] ", msg, true, true, "\n");
    }

    pub fn warn_always(&self, msg: &str) {
        self.write_message("[W] ", msg, false, true, "\n");
    }

    pub fn error(&self, msg: &str) {
        self.write_message("[E] ", msg, false, true, "\n");
    }

    pub fn raw(&self, msg: &str, terminator: &str) {
        self.write_message("", msg, false, false, terminator);
    }

    fn write_message(
        &self,
        prefix: &str,
        msg: &str,
        oneshot: bool,
        use_stderr: bool,
        terminator: &str,
    ) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dedup_key = msg.trim();
        if oneshot {
            if guard.seen_oneshot.contains(dedup_key) {
                return;
            }
            guard.seen_oneshot.insert(dedup_key.to_owned());
        }

        if let Some(ref mut file) = guard.file {
            let clean = strip_ansi_escapes(msg);
            let timestamp = format_local_timestamp();
            let _ = write!(file, "{timestamp}: {prefix}{clean}{terminator}");
            let _ = file.flush();
        } else if use_stderr {
            let mut stderr = io::stderr().lock();
            let _ = write!(stderr, "{prefix}{msg}{terminator}");
            let _ = stderr.flush();
        } else {
            let mut stdout = io::stdout().lock();
            let _ = write!(stdout, "{prefix}{msg}{terminator}");
            let _ = stdout.flush();
        }
    }
}

pub fn strip_ansi_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut idx = 0usize;

    while idx < bytes.len() {
        if bytes[idx] == b'\x1b' && idx + 1 < bytes.len() && bytes[idx + 1] == b'[' {
            let mut scan = idx + 2;
            while scan < bytes.len() && (bytes[scan].is_ascii_digit() || bytes[scan] == b';') {
                scan += 1;
            }
            if scan < bytes.len() && bytes[scan] == b'm' {
                idx = scan + 1;
                continue;
            }
        }
        let ch = input[idx..].chars().next().unwrap();
        output.push(ch);
        idx += ch.len_utf8();
    }

    output
}

fn format_local_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as libc::time_t;
    let millis = now.subsec_millis();

    let mut tm_buf: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm_buf` are valid pointers for `localtime_r`.
    let result = unsafe { libc::localtime_r(&secs, &mut tm_buf) };
    if result.is_null() {
        return format!("{secs}.{millis:03}");
    }

    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        tm_buf.tm_year + 1900,
        tm_buf.tm_mon + 1,
        tm_buf.tm_mday,
        tm_buf.tm_hour,
        tm_buf.tm_min,
        tm_buf.tm_sec,
        millis,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_sgr_codes_and_preserves_unterminated_escapes() {
        let colored = format!("Thermal: {STATUS_LIM} - Power: {STATUS_OK} - Match: {STATUS_ERR}");
        assert_eq!(
            strip_ansi_escapes(&colored),
            "Thermal: LIM - Power: OK - Match: ERR"
        );
        assert_eq!(strip_ansi_escapes("prefix\x1b[123tail"), "prefix\x1b[123tail");
        assert_eq!(strip_ansi_escapes("hello\x1b[mworld"), "helloworld");
    }

    #[test]
    fn timestamp_has_expected_format() {
        let stamp = format_local_timestamp();
        assert_eq!(stamp.len(), 23);
        assert_eq!(&stamp[4..5], "-");
        assert_eq!(&stamp[7..8], "-");
        assert_eq!(&stamp[10..11], " ");
        assert_eq!(&stamp[13..14], ":");
        assert_eq!(&stamp[16..17], ":");
        assert_eq!(&stamp[19..20], ".");
    }
}
