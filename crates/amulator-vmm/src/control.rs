use std::io::{BufRead, Read};
use std::path::Path;

pub const MAX_CONTROL_LINE_LEN: usize = 4096;
pub const MAX_CLIPBOARD_LEN: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Press,
    Release,
    Tap,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ControlCommand {
    Status,
    Stats,
    Pause,
    Resume,
    Quit,
    Key { code: u16, action: KeyAction },
    Rotate { clockwise: bool },
    Screenshot { path: String },
    SnapshotSave { zstd: bool, dir: String },
    SnapshotRestore { dir: String },
    SnapshotList { dir: String },
    SetClipboard { text: String },
    Battery { level: u8, ac: bool },
    Location { lat: f64, lon: f64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedControlRequest {
    pub versioned: bool,
    pub cmd: ControlCommand,
}

/// Reads at most `MAX_CONTROL_LINE_LEN` bytes for one newline-terminated command.
pub fn read_bounded_line<R: BufRead>(reader: &mut R) -> Result<Option<String>, String> {
    let mut buf = Vec::with_capacity(256);
    let mut limited = reader.take((MAX_CONTROL_LINE_LEN + 1) as u64);
    let n = limited
        .read_until(b'\n', &mut buf)
        .map_err(|e| format!("read error: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_CONTROL_LINE_LEN {
        return Err("line exceeds maximum length".to_string());
    }
    if buf.contains(&0) {
        return Err("NUL byte not allowed".to_string());
    }
    let s = std::str::from_utf8(&buf)
        .map_err(|_| "invalid UTF-8".to_string())?
        .trim_end_matches(['\r', '\n'])
        .to_string();
    Ok(Some(s))
}

fn validate_safe_path_arg(p: &str) -> Result<(), String> {
    if p.is_empty() || p.len() > 1024 || p.contains('\0') {
        return Err("invalid path".to_string());
    }
    for comp in Path::new(p).components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err("path traversal '..' not allowed".to_string());
        }
    }
    Ok(())
}

pub fn parse_control_line(raw: &str) -> Result<ParsedControlRequest, String> {
    if raw.len() > MAX_CONTROL_LINE_LEN {
        return Err("line exceeds maximum length".to_string());
    }
    if raw
        .chars()
        .any(|c| c == '\0' || (c.is_control() && c != '\t'))
    {
        return Err("control characters not allowed".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty command".to_string());
    }

    let (versioned, body) = if let Some(rest) = trimmed.strip_prefix("v1 ") {
        (true, rest.trim())
    } else if trimmed.starts_with('v')
        && trimmed
            .split_whitespace()
            .next()
            .is_some_and(|tok| tok.len() >= 2 && tok[1..].chars().all(|c| c.is_ascii_digit()))
    {
        let ver = trimmed.split_whitespace().next().unwrap_or("");
        return Err(format!("unsupported protocol version '{ver}'"));
    } else {
        (false, trimmed)
    };

    let cmd = if body == "status" {
        ControlCommand::Status
    } else if body == "stats" {
        ControlCommand::Stats
    } else if body == "pause" {
        ControlCommand::Pause
    } else if body == "resume" {
        ControlCommand::Resume
    } else if body == "quit" {
        ControlCommand::Quit
    } else if let Some(rest) = body.strip_prefix("key ") {
        let mut parts = rest.split_whitespace();
        let code_s = parts
            .next()
            .ok_or_else(|| "usage: key <code> [press|release|tap]".to_string())?;
        let code: u16 = code_s
            .parse()
            .map_err(|_| format!("invalid keycode '{code_s}'"))?;
        if !(1..=767).contains(&code) {
            return Err(format!("keycode {code} out of range 1..=767"));
        }
        let action = match parts.next() {
            None | Some("tap") => KeyAction::Tap,
            Some("press") => KeyAction::Press,
            Some("release") => KeyAction::Release,
            Some(other) => return Err(format!("invalid key action '{other}'")),
        };
        if parts.next().is_some() {
            return Err("unexpected extra arguments to key".to_string());
        }
        ControlCommand::Key { code, action }
    } else if let Some(rest) = body.strip_prefix("rotate ") {
        let clockwise = match rest.trim() {
            "right" | "cw" => true,
            "left" | "ccw" => false,
            other => return Err(format!("invalid rotate direction '{other}'")),
        };
        ControlCommand::Rotate { clockwise }
    } else if let Some(rest) = body.strip_prefix("screenshot ") {
        let path = rest.trim();
        validate_safe_path_arg(path)?;
        ControlCommand::Screenshot {
            path: path.to_string(),
        }
    } else if let Some(rest) = body.strip_prefix("save ") {
        parse_save_args(rest)?
    } else if let Some(rest) = body.strip_prefix("snapshot ") {
        let rest = rest.trim();
        if let Some(save_rest) = rest.strip_prefix("save ") {
            parse_save_args(save_rest)?
        } else if let Some(dir_rest) = rest.strip_prefix("restore ") {
            let dir = dir_rest.trim();
            validate_safe_path_arg(dir)?;
            ControlCommand::SnapshotRestore {
                dir: dir.to_string(),
            }
        } else if let Some(dir_rest) = rest.strip_prefix("list ") {
            let dir = dir_rest.trim();
            validate_safe_path_arg(dir)?;
            ControlCommand::SnapshotList {
                dir: dir.to_string(),
            }
        } else {
            return Err("usage: snapshot save|restore|list ...".to_string());
        }
    } else if let Some(rest) = body.strip_prefix("set-clipboard ") {
        if rest.len() > MAX_CLIPBOARD_LEN {
            return Err("clipboard text exceeds 2048 bytes".to_string());
        }
        ControlCommand::SetClipboard {
            text: rest.to_string(),
        }
    } else if let Some(rest) = body.strip_prefix("battery ") {
        let mut parts = rest.split_whitespace();
        let lvl_s = parts
            .next()
            .ok_or_else(|| "usage: battery <0..=100> [ac|off]".to_string())?;
        let level: u8 = lvl_s
            .parse()
            .map_err(|_| format!("invalid battery level '{lvl_s}'"))?;
        if level > 100 {
            return Err(format!("battery level {level} out of range 0..=100"));
        }
        let ac = match parts.next() {
            None | Some("ac") => true,
            Some("off") => false,
            Some(other) => return Err(format!("invalid power source '{other}' (expected ac|off)")),
        };
        if parts.next().is_some() {
            return Err("unexpected extra arguments to battery".to_string());
        }
        ControlCommand::Battery { level, ac }
    } else if let Some(rest) = body.strip_prefix("location ") {
        let mut parts = rest.split_whitespace();
        let lat_s = parts
            .next()
            .ok_or_else(|| "usage: location <lat> <lon>".to_string())?;
        let lon_s = parts
            .next()
            .ok_or_else(|| "usage: location <lat> <lon>".to_string())?;
        if parts.next().is_some() {
            return Err("unexpected extra arguments to location".to_string());
        }
        let lat: f64 = lat_s
            .parse()
            .map_err(|_| format!("invalid latitude '{lat_s}'"))?;
        let lon: f64 = lon_s
            .parse()
            .map_err(|_| format!("invalid longitude '{lon_s}'"))?;
        if !lat.is_finite() || !(-90.0..=90.0).contains(&lat) {
            return Err(format!("latitude {lat} out of range -90..=90"));
        }
        if !lon.is_finite() || !(-180.0..=180.0).contains(&lon) {
            return Err(format!("longitude {lon} out of range -180..=180"));
        }
        ControlCommand::Location { lat, lon }
    } else {
        return Err(format!("unknown command '{body}'"));
    };

    Ok(ParsedControlRequest { versioned, cmd })
}

fn parse_save_args(rest: &str) -> Result<ControlCommand, String> {
    let mut use_zstd = false;
    let mut dir_arg: Option<&str> = None;
    for p in rest.split_whitespace() {
        if p == "--zstd" {
            use_zstd = true;
        } else if dir_arg.is_none() {
            dir_arg = Some(p);
        } else {
            return Err("unexpected extra argument to save".to_string());
        }
    }
    let dir = dir_arg.ok_or_else(|| "usage: save [--zstd] <dir>".to_string())?;
    validate_safe_path_arg(dir)?;
    Ok(ControlCommand::SnapshotSave {
        zstd: use_zstd,
        dir: dir.to_string(),
    })
}

pub fn format_reply(versioned: bool, ok: bool, msg: &str) -> String {
    let tag = if ok { "OK" } else { "ERR" };
    if versioned {
        format!("v1 {tag} {msg}\n")
    } else {
        format!("{tag} {msg}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_versioned_and_legacy_commands() {
        assert_eq!(
            parse_control_line("v1 status").unwrap(),
            ParsedControlRequest {
                versioned: true,
                cmd: ControlCommand::Status
            }
        );
        assert_eq!(
            parse_control_line("v1 key 116 press").unwrap(),
            ParsedControlRequest {
                versioned: true,
                cmd: ControlCommand::Key {
                    code: 116,
                    action: KeyAction::Press
                }
            }
        );
        assert_eq!(
            parse_control_line("save --zstd /tmp/snap1").unwrap(),
            ParsedControlRequest {
                versioned: false,
                cmd: ControlCommand::SnapshotSave {
                    zstd: true,
                    dir: "/tmp/snap1".into()
                }
            }
        );
        assert_eq!(
            parse_control_line("v1 snapshot list /tmp/snaps").unwrap(),
            ParsedControlRequest {
                versioned: true,
                cmd: ControlCommand::SnapshotList {
                    dir: "/tmp/snaps".into()
                }
            }
        );
        assert_eq!(
            parse_control_line("v1 battery 75 off").unwrap(),
            ParsedControlRequest {
                versioned: true,
                cmd: ControlCommand::Battery {
                    level: 75,
                    ac: false
                }
            }
        );
        assert_eq!(
            parse_control_line("battery 100").unwrap(),
            ParsedControlRequest {
                versioned: false,
                cmd: ControlCommand::Battery {
                    level: 100,
                    ac: true
                }
            }
        );
        assert_eq!(
            parse_control_line("v1 location 37.7749 -122.4194").unwrap(),
            ParsedControlRequest {
                versioned: true,
                cmd: ControlCommand::Location {
                    lat: 37.7749,
                    lon: -122.4194
                }
            }
        );
    }

    #[test]
    fn rejects_untrusted_and_malformed_control_inputs() {
        assert!(parse_control_line("v99 status").is_err());
        assert!(parse_control_line("v1 key 0 tap").is_err());
        assert!(parse_control_line("v1 key 9999 tap").is_err());
        assert!(parse_control_line("v1 rotate upside_down").is_err());
        assert!(parse_control_line("v1 screenshot ../secret.png").is_err());
        assert!(parse_control_line("v1 snapshot save ../../escape").is_err());
        assert!(parse_control_line("v1 battery 101 ac").is_err());
        assert!(parse_control_line("v1 battery 50 nuclear").is_err());
        assert!(parse_control_line("v1 location 91.0 0.0").is_err());
        assert!(parse_control_line("v1 location 0.0 -181.0").is_err());
        assert!(parse_control_line("v1 location NaN 0.0").is_err());
        assert!(parse_control_line("v1 status\x00").is_err());
        let big = format!("v1 set-clipboard {}", "a".repeat(MAX_CLIPBOARD_LEN + 1));
        assert!(parse_control_line(&big).is_err());

        let too_long = format!("{}\n", "x".repeat(MAX_CONTROL_LINE_LEN + 5));
        let mut cur = Cursor::new(too_long.into_bytes());
        assert!(read_bounded_line(&mut cur).is_err());
    }
}
