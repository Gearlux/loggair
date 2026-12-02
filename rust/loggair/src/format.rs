//! Loguru-compatible format compiler and structured JSON-lines serializer.
//!
//! Loggair shares config files (`loggair.yaml`, `~/.config/loggair/config.yaml`)
//! between Python and Rust, so `console_format` and `file_format` accept the exact
//! Loguru template syntax:
//! `<green>{time:YYYY-MM-DD HH:mm:ss}</green> | <level>{level: <8}</level> | ...`
//!
//! Markup tags are validated eagerly at `configure_logging` time so malformed
//! color tags fail fast, matching Loguru's `logger.add()` contract.

use std::fmt::Write as _;

use chrono::{DateTime, Local};
use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::error::LoggairError;
use crate::level::Level;

/// A single log event passed through filters and formatted for sinks.
#[derive(Debug, Clone)]
pub struct Record<'a> {
    pub timestamp: DateTime<Local>,
    pub elapsed_secs: f64,
    pub level: Level,
    pub name: &'a str,
    pub module: &'a str,
    pub function: &'a str,
    pub file_name: &'a str,
    pub file_path: &'a str,
    pub line: u32,
    pub message: &'a str,
    pub pid: u32,
    pub process_name: &'a str,
    pub thread_id: u64,
    pub thread_name: &'a str,
    pub rank_tag: &'a str,
    pub context_tag: &'a str,
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StyleTag {
    Level,
    Ansi(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
}

#[derive(Debug, Clone)]
struct PadSpec {
    align: Align,
    width: usize,
    fill: char,
}

#[derive(Debug, Clone)]
enum Segment {
    Literal(String),
    StyleOpen(StyleTag),
    StyleClose,
    Time(String),
    Level(Option<PadSpec>),
    Name(Option<PadSpec>),
    Module(Option<PadSpec>),
    Function(Option<PadSpec>),
    Line(Option<PadSpec>),
    FileName(Option<PadSpec>),
    FilePath(Option<PadSpec>),
    Message(Option<PadSpec>),
    ProcessId(Option<PadSpec>),
    ProcessName(Option<PadSpec>),
    ThreadId(Option<PadSpec>),
    ThreadName(Option<PadSpec>),
    ExtraKey(String, Option<PadSpec>),
    ExtraAll,
    UnknownField(String),
}

/// Pre-compiled sink format template.
#[derive(Debug, Clone)]
pub struct CompiledFormat {
    raw: String,
    segments: Vec<Segment>,
}

fn lookup_style_tag(tag: &str) -> Option<StyleTag> {
    match tag {
        "level" | "lvl" => Some(StyleTag::Level),
        "bold" | "b" => Some(StyleTag::Ansi("\x1b[1m")),
        "dim" | "d" => Some(StyleTag::Ansi("\x1b[2m")),
        "italic" | "i" => Some(StyleTag::Ansi("\x1b[3m")),
        "underline" | "u" => Some(StyleTag::Ansi("\x1b[4m")),
        "black" | "k" => Some(StyleTag::Ansi("\x1b[30m")),
        "red" | "r" => Some(StyleTag::Ansi("\x1b[31m")),
        "green" | "g" => Some(StyleTag::Ansi("\x1b[32m")),
        "yellow" | "y" => Some(StyleTag::Ansi("\x1b[33m")),
        "blue" | "e" => Some(StyleTag::Ansi("\x1b[34m")),
        "magenta" | "m" => Some(StyleTag::Ansi("\x1b[35m")),
        "cyan" | "c" => Some(StyleTag::Ansi("\x1b[36m")),
        "white" | "w" => Some(StyleTag::Ansi("\x1b[37m")),
        "BLACK" | "K" => Some(StyleTag::Ansi("\x1b[40m")),
        "RED" | "R" => Some(StyleTag::Ansi("\x1b[41m")),
        "GREEN" | "G" => Some(StyleTag::Ansi("\x1b[42m")),
        "YELLOW" | "Y" => Some(StyleTag::Ansi("\x1b[43m")),
        "BLUE" | "E" => Some(StyleTag::Ansi("\x1b[44m")),
        "MAGENTA" | "M" => Some(StyleTag::Ansi("\x1b[45m")),
        "CYAN" | "C" => Some(StyleTag::Ansi("\x1b[46m")),
        "WHITE" | "W" => Some(StyleTag::Ansi("\x1b[47m")),
        _ => None,
    }
}

fn parse_pad_spec(spec: &str) -> Option<PadSpec> {
    if spec.is_empty() {
        return None;
    }
    let chars: Vec<char> = spec.chars().collect();
    if chars.len() >= 2 && (chars[1] == '<' || chars[1] == '>') {
        let width = spec[chars[0].len_utf8() + 1..].parse::<usize>().ok()?;
        return Some(PadSpec {
            align: if chars[1] == '<' {
                Align::Left
            } else {
                Align::Right
            },
            width,
            fill: chars[0],
        });
    }
    if chars[0] == '<' || chars[0] == '>' {
        let width = spec[1..].parse::<usize>().ok()?;
        return Some(PadSpec {
            align: if chars[0] == '<' {
                Align::Left
            } else {
                Align::Right
            },
            width,
            fill: ' ',
        });
    }
    if let Ok(width) = spec.parse::<usize>() {
        return Some(PadSpec {
            align: Align::Left,
            width,
            fill: ' ',
        });
    }
    None
}

/// Convert Loguru's `{time:YYYY-MM-DD HH:mm:ss.SSS}` tokens into `chrono` strftime specifiers.
fn loguru_time_to_chrono(pattern: &str) -> String {
    if pattern.is_empty() {
        return "%Y-%m-%dT%H:%M:%S%.6f%:z".to_string();
    }
    let mut out = String::with_capacity(pattern.len() + 8);
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rem = &pattern[i..];
        if rem.starts_with("YYYY") {
            out.push_str("%Y");
            i += 4;
        } else if rem.starts_with("YY") {
            out.push_str("%y");
            i += 2;
        } else if rem.starts_with("MM") {
            out.push_str("%m");
            i += 2;
        } else if rem.starts_with("DD") {
            out.push_str("%d");
            i += 2;
        } else if rem.starts_with("HH") {
            out.push_str("%H");
            i += 2;
        } else if rem.starts_with("mm") {
            out.push_str("%M");
            i += 2;
        } else if rem.starts_with("ss.SSSSSS") {
            out.push_str("%S.%6f");
            i += 9;
        } else if rem.starts_with("ss.SSS") {
            out.push_str("%S.%3f");
            i += 6;
        } else if rem.starts_with("SSSSSS") {
            out.push_str("%6f");
            i += 6;
        } else if rem.starts_with("SSS") {
            out.push_str("%3f");
            i += 3;
        } else if rem.starts_with("ss") {
            out.push_str("%S");
            i += 2;
        } else if rem.starts_with("ZZ") {
            out.push_str("%:z");
            i += 2;
        } else if rem.starts_with('Z') {
            out.push_str("%z");
            i += 1;
        } else {
            let ch = rem.chars().next().unwrap_or(' ');
            if ch == '%' {
                out.push_str("%%");
            } else {
                out.push(ch);
            }
            i += ch.len_utf8();
        }
    }
    out
}

fn parse_field_segment(expr: &str) -> Segment {
    let (field, spec) = match expr.split_once(':') {
        Some((f, s)) => (f.trim(), s),
        None => (expr.trim(), ""),
    };
    if field == "time" {
        return Segment::Time(loguru_time_to_chrono(spec));
    }
    let pad = parse_pad_spec(spec);
    match field {
        "level" | "level.name" => Segment::Level(pad),
        "name" => Segment::Name(pad),
        "module" => Segment::Module(pad),
        "function" => Segment::Function(pad),
        "line" => Segment::Line(pad),
        "file" | "file.name" => Segment::FileName(pad),
        "file.path" => Segment::FilePath(pad),
        "message" => Segment::Message(pad),
        "process" | "process.id" => Segment::ProcessId(pad),
        "process.name" => Segment::ProcessName(pad),
        "thread" | "thread.id" => Segment::ThreadId(pad),
        "thread.name" => Segment::ThreadName(pad),
        "extra" => Segment::ExtraAll,
        other => {
            if let Some(inner) = other
                .strip_prefix("extra[")
                .and_then(|s| s.strip_suffix(']'))
            {
                let key = inner.trim_matches(|c| c == '\'' || c == '"');
                Segment::ExtraKey(key.to_string(), pad)
            } else {
                Segment::UnknownField(other.to_string())
            }
        }
    }
}

fn write_padded(out: &mut String, text: &str, pad: &Option<PadSpec>) {
    let Some(p) = pad else {
        out.push_str(text);
        return;
    };
    let len = text.chars().count();
    if len >= p.width {
        out.push_str(text);
        return;
    }
    let diff = p.width - len;
    match p.align {
        Align::Left => {
            out.push_str(text);
            for _ in 0..diff {
                out.push(p.fill);
            }
        }
        Align::Right => {
            for _ in 0..diff {
                out.push(p.fill);
            }
            out.push_str(text);
        }
    }
}

impl CompiledFormat {
    /// Compile and validate `template`, rejecting malformed color markup tags.
    pub fn compile(template: &str, setting_name: &str) -> Result<Self, LoggairError> {
        let mut segments = Vec::new();
        let mut literal = String::new();
        let mut tag_stack: Vec<String> = Vec::new();

        let chars: Vec<char> = template.chars().collect();
        let mut i = 0;

        let flush_lit = |lit: &mut String, segs: &mut Vec<Segment>| {
            if !lit.is_empty() {
                segs.push(Segment::Literal(std::mem::take(lit)));
            }
        };

        while i < chars.len() {
            match chars[i] {
                '{' => {
                    if i + 1 < chars.len() && chars[i + 1] == '{' {
                        literal.push('{');
                        i += 2;
                        continue;
                    }
                    let start = i + 1;
                    let mut end = start;
                    while end < chars.len() && chars[end] != '}' {
                        end += 1;
                    }
                    if end >= chars.len() {
                        return Err(LoggairError::InvalidFormat {
                            setting: setting_name.to_string(),
                            message: "unmatched '{' in format string".to_string(),
                        });
                    }
                    flush_lit(&mut literal, &mut segments);
                    let expr: String = chars[start..end].iter().collect();
                    segments.push(parse_field_segment(&expr));
                    i = end + 1;
                }
                '}' => {
                    if i + 1 < chars.len() && chars[i + 1] == '}' {
                        literal.push('}');
                        i += 2;
                        continue;
                    }
                    return Err(LoggairError::InvalidFormat {
                        setting: setting_name.to_string(),
                        message: "single '}' encountered in format string".to_string(),
                    });
                }
                '<' => {
                    // Check for a potential `<tag>` or `</tag>` (no spaces/braces inside).
                    let start = i + 1;
                    let mut end = start;
                    while end < chars.len()
                        && chars[end] != '>'
                        && chars[end] != '<'
                        && chars[end] != '{'
                    {
                        end += 1;
                    }
                    if end < chars.len() && chars[end] == '>' && end > start {
                        let raw_tag: String = chars[start..end].iter().collect();
                        // Escaped `\<` is literal; spaces such as `< 8` were handled inside `{...}`,
                        // while `<unknown>` outside braces is a markup tag candidate.
                        if !raw_tag.contains(' ') {
                            if let Some(closing) = raw_tag.strip_prefix('/') {
                                let Some(opened) = tag_stack.pop() else {
                                    return Err(LoggairError::InvalidFormat {
                                        setting: setting_name.to_string(),
                                        message: format!("closing tag '</{closing}>' has no matching opening tag"),
                                    });
                                };
                                if !closing.is_empty() && closing != opened {
                                    return Err(LoggairError::InvalidFormat {
                                        setting: setting_name.to_string(),
                                        message: format!(
                                            "mismatched closing tag '</{closing}>' (expected '</{opened}>')"
                                        ),
                                    });
                                }
                                flush_lit(&mut literal, &mut segments);
                                segments.push(Segment::StyleClose);
                                i = end + 1;
                                continue;
                            } else if let Some(style) = lookup_style_tag(&raw_tag) {
                                tag_stack.push(raw_tag);
                                flush_lit(&mut literal, &mut segments);
                                segments.push(Segment::StyleOpen(style));
                                i = end + 1;
                                continue;
                            } else {
                                return Err(LoggairError::InvalidFormat {
                                    setting: setting_name.to_string(),
                                    message: format!("unknown color/style directive '<{raw_tag}>'"),
                                });
                            }
                        }
                    }
                    literal.push('<');
                    i += 1;
                }
                ch => {
                    literal.push(ch);
                    i += 1;
                }
            }
        }

        if let Some(unclosed) = tag_stack.pop() {
            return Err(LoggairError::InvalidFormat {
                setting: setting_name.to_string(),
                message: format!("unclosed color/style tag '<{unclosed}>'"),
            });
        }

        flush_lit(&mut literal, &mut segments);
        Ok(Self {
            raw: template.to_string(),
            segments,
        })
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Render `record` into a single line (without trailing newline), or return
    /// `Err(field_name)` if the template references a missing field (mirroring
    /// Loguru's per-record stderr warning + record drop).
    pub fn render(&self, record: &Record<'_>, colorize: bool) -> Result<String, String> {
        let mut out = String::with_capacity(self.raw.len() + record.message.len() + 32);
        let mut active_styles: Vec<&'static str> = Vec::new();

        for seg in &self.segments {
            match seg {
                Segment::Literal(s) => out.push_str(s),
                Segment::StyleOpen(tag) => {
                    if colorize {
                        let code = match tag {
                            StyleTag::Level => record.level.ansi_style(),
                            StyleTag::Ansi(c) => c,
                        };
                        active_styles.push(code);
                        out.push_str(code);
                    }
                }
                Segment::StyleClose => {
                    if colorize {
                        active_styles.pop();
                        out.push_str("\x1b[0m");
                        for &code in &active_styles {
                            out.push_str(code);
                        }
                    }
                }
                Segment::Time(fmt_str) => {
                    let _ = write!(out, "{}", record.timestamp.format(fmt_str));
                }
                Segment::Level(pad) => write_padded(&mut out, record.level.as_str(), pad),
                Segment::Name(pad) => write_padded(&mut out, record.name, pad),
                Segment::Module(pad) => write_padded(&mut out, record.module, pad),
                Segment::Function(pad) => write_padded(&mut out, record.function, pad),
                Segment::Line(pad) => {
                    let buf = record.line.to_string();
                    write_padded(&mut out, &buf, pad);
                }
                Segment::FileName(pad) => write_padded(&mut out, record.file_name, pad),
                Segment::FilePath(pad) => write_padded(&mut out, record.file_path, pad),
                Segment::Message(pad) => write_padded(&mut out, record.message, pad),
                Segment::ProcessId(pad) => {
                    let buf = record.pid.to_string();
                    write_padded(&mut out, &buf, pad);
                }
                Segment::ProcessName(pad) => write_padded(&mut out, record.process_name, pad),
                Segment::ThreadId(pad) => {
                    let buf = record.thread_id.to_string();
                    write_padded(&mut out, &buf, pad);
                }
                Segment::ThreadName(pad) => write_padded(&mut out, record.thread_name, pad),
                Segment::ExtraKey(key, pad) => match key.as_str() {
                    "rank_tag" => write_padded(&mut out, record.rank_tag, pad),
                    "context_tag" => write_padded(&mut out, record.context_tag, pad),
                    other => {
                        let Some(val) = record.extra.get(other) else {
                            return Err(format!("extra[{other:?}]"));
                        };
                        let rendered = match val {
                            Value::String(s) => s.clone(),
                            v => v.to_string(),
                        };
                        write_padded(&mut out, &rendered, pad);
                    }
                },
                Segment::ExtraAll => {
                    let mut map = record.extra.clone();
                    map.insert(
                        "rank_tag".to_string(),
                        Value::String(record.rank_tag.to_string()),
                    );
                    map.insert(
                        "context_tag".to_string(),
                        Value::String(record.context_tag.to_string()),
                    );
                    let rendered = serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string());
                    out.push_str(&rendered);
                }
                Segment::UnknownField(field) => {
                    return Err(field.clone());
                }
            }
        }

        if colorize && !active_styles.is_empty() {
            out.push_str("\x1b[0m");
        }
        Ok(out)
    }

    /// Serialize `record` into a single JSON line (`serialize: true` schema),
    /// embedding the plain (uncolorized) formatted text alongside structured fields.
    pub fn render_json(&self, record: &Record<'_>) -> Result<String, String> {
        let plain = self.render(record, false)?;
        let mut extra = record.extra.clone();
        extra
            .entry("rank_tag".to_string())
            .or_insert_with(|| Value::String(record.rank_tag.to_string()));
        extra
            .entry("context_tag".to_string())
            .or_insert_with(|| Value::String(record.context_tag.to_string()));

        let ts_secs = record.timestamp.timestamp() as f64
            + f64::from(record.timestamp.timestamp_subsec_nanos()) * 1e-9;

        let payload = json!({
            "text": format!("{plain}\n"),
            "record": {
                "elapsed": {
                    "repr": format!("{:.6}s", record.elapsed_secs),
                    "seconds": record.elapsed_secs,
                },
                "exception": Value::Null,
                "extra": extra,
                "file": {
                    "name": record.file_name,
                    "path": record.file_path,
                },
                "function": record.function,
                "level": {
                    "icon": "",
                    "name": record.level.as_str(),
                    "no": record.level.no(),
                },
                "line": record.line,
                "message": record.message,
                "module": record.module,
                "name": record.name,
                "process": {
                    "id": record.pid,
                    "name": record.process_name,
                },
                "thread": {
                    "id": record.thread_id,
                    "name": record.thread_name,
                },
                "time": {
                    "repr": record.timestamp.to_rfc3339(),
                    "timestamp": ts_secs,
                },
            }
        });

        serde_json::to_string(&payload).map_err(|e| e.to_string())
    }
}
