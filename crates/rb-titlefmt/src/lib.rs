use rb_core::{Track, format_duration_ms};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TitleFmtError {
    #[error("unterminated conditional '[' at byte {0}")]
    UnterminatedConditional(usize),
    #[error("unexpected ']' at byte {0}")]
    UnexpectedClosingBracket(usize),
    #[error("unterminated field '%' at byte {0}")]
    UnterminatedField(usize),
    #[error("unterminated function call '${0}' at byte {1}")]
    UnterminatedFunction(String, usize),
    #[error("invalid query syntax: {0}")]
    InvalidQuery(String),
}

/// A styled text segment produced by `$rgb(r,g,b)` markers in a Title Formatting pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledSpan {
    pub text: String,
    pub color: Option<[u8; 3]>,
}

const RGB_SENTINEL_START: &str = "\x1b[RGB:";
const RGB_SENTINEL_RESET: &str = "\x1b[RGB:RESET]";

/// Splits a formatted string containing internal `$rgb(...)` sentinels into `StyledSpan`s.
pub fn parse_styled_spans(raw: &str) -> Vec<StyledSpan> {
    let mut spans = Vec::new();
    let mut cur_color: Option<[u8; 3]> = None;
    let mut rest = raw;

    while !rest.is_empty() {
        if let Some(pos) = rest.find(RGB_SENTINEL_START) {
            if pos > 0 {
                spans.push(StyledSpan {
                    text: rest[..pos].to_string(),
                    color: cur_color,
                });
            }
            let after = &rest[pos..];
            if let Some(stripped) = after.strip_prefix(RGB_SENTINEL_RESET) {
                cur_color = None;
                rest = stripped;
            } else if let Some(end_bracket) = after.find(']') {
                let payload = &after[RGB_SENTINEL_START.len()..end_bracket];
                let mut parts = payload.split(',');
                if let (Some(r), Some(g), Some(b)) = (
                    parts.next().and_then(|s| s.parse::<u8>().ok()),
                    parts.next().and_then(|s| s.parse::<u8>().ok()),
                    parts.next().and_then(|s| s.parse::<u8>().ok()),
                ) {
                    cur_color = Some([r, g, b]);
                }
                rest = &after[end_bracket + 1..];
            } else {
                spans.push(StyledSpan {
                    text: after.to_string(),
                    color: cur_color,
                });
                break;
            }
        } else {
            spans.push(StyledSpan {
                text: rest.to_string(),
                color: cur_color,
            });
            break;
        }
    }
    spans
}

pub fn strip_style_sentinels(raw: &str) -> String {
    if !raw.contains(RGB_SENTINEL_START) {
        return raw.to_string();
    }
    parse_styled_spans(raw)
        .into_iter()
        .map(|s| s.text)
        .collect()
}

/// Compiled Title Formatting abstract syntax tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleFormat {
    nodes: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Literal(String),
    Field(String),
    Conditional(Vec<Node>),
    Func { name: String, args: Vec<Vec<Node>> },
}

/// Evaluation result with foobar2000-style truthiness (`present`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalValue {
    pub text: String,
    pub present: bool,
}

impl EvalValue {
    fn empty() -> Self {
        Self {
            text: String::new(),
            present: false,
        }
    }

    fn literal(s: impl Into<String>) -> Self {
        Self {
            text: s.into(),
            present: false,
        }
    }

    fn present(s: impl Into<String>) -> Self {
        Self {
            text: s.into(),
            present: true,
        }
    }
}

impl TitleFormat {
    /// Compiles a foobar2000 title formatting pattern into an AST.
    pub fn compile(input: &str) -> Result<Self, TitleFmtError> {
        let mut p = Parser {
            bytes: input.as_bytes(),
            pos: 0,
        };
        let nodes = p.parse_sequence(StopAt::Eof)?;
        Ok(Self { nodes })
    }

    /// Evaluates the compiled pattern against a `Track` (stripping any `$rgb(...)` markers).
    pub fn evaluate(&self, track: &Track) -> String {
        strip_style_sentinels(&eval_nodes(&self.nodes, track).text)
    }

    /// Evaluates the compiled pattern into styled spans honoring `$rgb(r,g,b)` / `$rgb()`.
    pub fn evaluate_styled(&self, track: &Track) -> Vec<StyledSpan> {
        parse_styled_spans(&eval_nodes(&self.nodes, track).text)
    }

    /// Evaluates and returns both text and truthiness.
    pub fn evaluate_with_truth(&self, track: &Track) -> EvalValue {
        eval_nodes(&self.nodes, track)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopAt {
    Eof,
    Bracket,
    FuncArg,
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_sequence(&mut self, stop: StopAt) -> Result<Vec<Node>, TitleFmtError> {
        let mut nodes = Vec::new();
        let mut lit = String::new();

        while let Some(b) = self.peek() {
            match b {
                b']' if stop == StopAt::Bracket => {
                    self.pos += 1;
                    flush_lit(&mut lit, &mut nodes);
                    return Ok(nodes);
                }
                b']' if stop == StopAt::Eof => {
                    return Err(TitleFmtError::UnexpectedClosingBracket(self.pos));
                }
                b',' | b')' if stop == StopAt::FuncArg => {
                    flush_lit(&mut lit, &mut nodes);
                    return Ok(nodes);
                }
                b'\'' => {
                    self.pos += 1;
                    if self.peek() == Some(b'\'') {
                        // '' escapes a literal single quote
                        self.pos += 1;
                        lit.push('\'');
                    } else {
                        while let Some(c) = self.peek_char() {
                            if c == '\'' {
                                self.pos += 1;
                                break;
                            }
                            lit.push(c);
                            self.pos += c.len_utf8();
                        }
                    }
                }
                b'[' => {
                    let start = self.pos;
                    self.pos += 1;
                    flush_lit(&mut lit, &mut nodes);
                    let inner = self.parse_sequence(StopAt::Bracket).map_err(|e| match e {
                        TitleFmtError::UnterminatedConditional(_) => TitleFmtError::UnterminatedConditional(start),
                        other => other,
                    })?;
                    nodes.push(Node::Conditional(inner));
                }
                b'%' => {
                    let start = self.pos;
                    self.pos += 1;
                    if self.peek() == Some(b'%') {
                        self.pos += 1;
                        lit.push('%');
                        continue;
                    }
                    flush_lit(&mut lit, &mut nodes);
                    let mut name = String::new();
                    let mut closed = false;
                    while let Some(c) = self.peek_char() {
                        self.pos += c.len_utf8();
                        if c == '%' {
                            closed = true;
                            break;
                        }
                        name.push(c);
                    }
                    if !closed {
                        return Err(TitleFmtError::UnterminatedField(start));
                    }
                    nodes.push(Node::Field(name));
                }
                b'$' => {
                    let start = self.pos;
                    self.pos += 1;
                    if self.peek() == Some(b'$') {
                        self.pos += 1;
                        lit.push('$');
                        continue;
                    }
                    let mut name = String::new();
                    while let Some(c) = self.peek_char() {
                        if c == '(' || !is_ident_char(c) {
                            break;
                        }
                        name.push(c);
                        self.pos += c.len_utf8();
                    }
                    if name.is_empty() || self.peek() != Some(b'(') {
                        lit.push('$');
                        lit.push_str(&name);
                        continue;
                    }
                    flush_lit(&mut lit, &mut nodes);
                    self.pos += 1; // consume '('
                    let mut args = Vec::new();
                    if self.peek() == Some(b')') {
                        self.pos += 1;
                    } else {
                        loop {
                            let arg = self.parse_sequence(StopAt::FuncArg)?;
                            args.push(arg);
                            match self.peek() {
                                Some(b',') => {
                                    self.pos += 1;
                                }
                                Some(b')') => {
                                    self.pos += 1;
                                    break;
                                }
                                _ => {
                                    return Err(TitleFmtError::UnterminatedFunction(name, start));
                                }
                            }
                        }
                    }
                    nodes.push(Node::Func {
                        name: name.to_ascii_lowercase(),
                        args,
                    });
                }
                _ => {
                    let c = self.peek_char().expect("valid utf8");
                    lit.push(c);
                    self.pos += c.len_utf8();
                }
            }
        }

        match stop {
            StopAt::Bracket => Err(TitleFmtError::UnterminatedConditional(self.pos)),
            StopAt::FuncArg => Err(TitleFmtError::UnterminatedFunction(String::new(), self.pos)),
            StopAt::Eof => {
                flush_lit(&mut lit, &mut nodes);
                Ok(nodes)
            }
        }
    }

    fn peek_char(&self) -> Option<char> {
        let rest = std::str::from_utf8(&self.bytes[self.pos..]).ok()?;
        rest.chars().next()
    }
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn flush_lit(lit: &mut String, nodes: &mut Vec<Node>) {
    if !lit.is_empty() {
        nodes.push(Node::Literal(std::mem::take(lit)));
    }
}

fn eval_nodes(nodes: &[Node], track: &Track) -> EvalValue {
    let mut out = String::new();
    let mut any_present = false;

    for node in nodes {
        match node {
            Node::Literal(s) => out.push_str(s),
            Node::Field(name) => {
                let v = resolve_field(name, track);
                any_present |= v.present;
                out.push_str(&v.text);
            }
            Node::Conditional(inner) => {
                let v = eval_nodes(inner, track);
                if v.present {
                    any_present = true;
                    out.push_str(&v.text);
                }
            }
            Node::Func { name, args } => {
                let v = eval_func(name, args, track);
                any_present |= v.present;
                out.push_str(&v.text);
            }
        }
    }

    EvalValue {
        text: out,
        present: any_present,
    }
}

/// Resolves a foobar2000 `%field%` reference against `Track`.
pub fn resolve_field(name: &str, track: &Track) -> EvalValue {
    let key = name.trim().to_ascii_lowercase();
    match key.as_str() {
        "title" => {
            if let Some(v) = track.tags.get_first("TITLE") {
                EvalValue::present(v)
            } else {
                let fname = track
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Unknown");
                EvalValue::literal(fname)
            }
        }
        "artist" => {
            if let Some(v) = track
                .tags
                .get_first("ARTIST")
                .or_else(|| track.tags.get_first("ALBUM ARTIST"))
                .or_else(|| track.tags.get_first("ALBUMARTIST"))
                .or_else(|| track.tags.get_first("COMPOSER"))
                .or_else(|| track.tags.get_first("PERFORMER"))
            {
                EvalValue::present(v)
            } else {
                EvalValue::literal("?")
            }
        }
        "album artist" | "albumartist" => {
            if let Some(v) = track
                .tags
                .get_first("ALBUM ARTIST")
                .or_else(|| track.tags.get_first("ALBUMARTIST"))
                .or_else(|| track.tags.get_first("ARTIST"))
            {
                EvalValue::present(v)
            } else {
                EvalValue::literal("?")
            }
        }
        "track artist" => {
            let album_artist = track
                .tags
                .get_first("ALBUM ARTIST")
                .or_else(|| track.tags.get_first("ALBUMARTIST"));
            let artist = track.tags.get_first("ARTIST");
            match (album_artist, artist) {
                (Some(aa), Some(a)) if !aa.eq_ignore_ascii_case(a) => EvalValue::present(a),
                _ => EvalValue::empty(),
            }
        }
        "album" => match track.tags.get_first("ALBUM") {
            Some(v) => EvalValue::present(v),
            None => EvalValue::empty(),
        },
        "date" | "year" => match track.tags.get_first("DATE").or_else(|| track.tags.get_first("YEAR")) {
            Some(v) => EvalValue::present(v),
            None => EvalValue::empty(),
        },
        "tracknumber" | "track" => match track.tags.get_first("TRACKNUMBER") {
            Some(v) => {
                let base = v.split('/').next().unwrap_or(v).trim();
                if let Ok(n) = base.parse::<u32>() {
                    EvalValue::present(format!("{n:02}"))
                } else {
                    EvalValue::present(base)
                }
            }
            None => EvalValue::empty(),
        },
        "discnumber" | "disc" => match track.tags.get_first("DISCNUMBER") {
            Some(v) => EvalValue::present(v.split('/').next().unwrap_or(v).trim()),
            None => EvalValue::empty(),
        },
        "length" => EvalValue::present(format_duration_ms(track.effective_duration_ms())),
        "length_seconds" => {
            EvalValue::present((track.effective_duration_ms() / 1000).to_string())
        }
        "codec" => {
            if track.audio.codec.is_empty() {
                EvalValue::empty()
            } else {
                EvalValue::present(&track.audio.codec)
            }
        }
        "bitrate" => match track.audio.bitrate_kbps {
            Some(b) => EvalValue::present(b.to_string()),
            None => EvalValue::empty(),
        },
        "samplerate" => {
            if track.audio.sample_rate > 0 {
                EvalValue::present(track.audio.sample_rate.to_string())
            } else {
                EvalValue::empty()
            }
        }
        "channels" => match track.audio.channels {
            1 => EvalValue::present("mono"),
            2 => EvalValue::present("stereo"),
            n if n > 0 => EvalValue::present(format!("{n}ch")),
            _ => EvalValue::empty(),
        },
        "filename" => EvalValue::present(
            track
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(""),
        ),
        "filename_ext" => EvalValue::present(
            track
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(""),
        ),
        "directoryname" => EvalValue::present(
            track
                .path
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .unwrap_or(""),
        ),
        "path" => EvalValue::present(track.path.to_string_lossy().into_owned()),
        "filesize" => EvalValue::present(track.file_size.to_string()),
        "rating" => match track.rating {
            Some(r) => EvalValue::present(r.to_string()),
            None => EvalValue::empty(),
        },
        "play_count" => EvalValue::present(track.play_count.to_string()),
        "added" => {
            if track.added_unix_secs > 0 {
                EvalValue::present(track.added_unix_secs.to_string())
            } else {
                EvalValue::empty()
            }
        }
        "last_played" => match track.last_played_unix_secs {
            Some(ts) if ts > 0 => EvalValue::present(ts.to_string()),
            _ => EvalValue::empty(),
        },
        "replaygain_track_gain" => match track.replay_gain.track_gain_db {
            Some(g) => EvalValue::present(format!("{g:+.2} dB")),
            None => EvalValue::empty(),
        },
        "replaygain_album_gain" => match track.replay_gain.album_gain_db {
            Some(g) => EvalValue::present(format!("{g:+.2} dB")),
            None => EvalValue::empty(),
        },
        _ => {
            let vals = track.tags.get_all(&key);
            if vals.is_empty() {
                EvalValue::empty()
            } else {
                EvalValue::present(vals.join(", "))
            }
        }
    }
}

fn eval_func(name: &str, args: &[Vec<Node>], track: &Track) -> EvalValue {
    let arg = |i: usize| -> EvalValue {
        args.get(i)
            .map(|n| eval_nodes(n, track))
            .unwrap_or_else(EvalValue::empty)
    };

    match name {
        "if" => {
            let cond = arg(0);
            if cond.present { arg(1) } else { arg(2) }
        }
        "if2" => {
            let first = arg(0);
            if first.present { first } else { arg(1) }
        }
        "if3" => {
            for i in 0..args.len() {
                let v = arg(i);
                if v.present {
                    return v;
                }
            }
            EvalValue::empty()
        }
        "ifequal" => {
            let a = arg(0).text.trim().parse::<i64>().ok();
            let b = arg(1).text.trim().parse::<i64>().ok();
            if a.is_some() && a == b { arg(2) } else { arg(3) }
        }
        "ifgreater" => {
            let a = arg(0).text.trim().parse::<i64>().unwrap_or(0);
            let b = arg(1).text.trim().parse::<i64>().unwrap_or(0);
            if a > b { arg(2) } else { arg(3) }
        }
        "iflonger" => {
            let s = arg(0).text;
            let len = arg(1).text.trim().parse::<usize>().unwrap_or(0);
            if s.chars().count() > len { arg(2) } else { arg(3) }
        }
        "and" => {
            let all = !args.is_empty() && (0..args.len()).all(|i| arg(i).present);
            EvalValue {
                text: String::new(),
                present: all,
            }
        }
        "or" => {
            let any = (0..args.len()).any(|i| arg(i).present);
            EvalValue {
                text: String::new(),
                present: any,
            }
        }
        "not" => EvalValue {
            text: String::new(),
            present: !arg(0).present,
        },
        "num" => {
            let n = arg(0).text.trim().parse::<i64>().unwrap_or(0);
            let width = arg(1).text.trim().parse::<usize>().unwrap_or(1);
            EvalValue::present(format!("{n:0width$}"))
        }
        "pad" | "pad_right" => {
            let s = arg(0).text;
            let width = arg(1).text.trim().parse::<usize>().unwrap_or(0);
            let pad_ch = arg(2).text.chars().next().unwrap_or(' ');
            let count = s.chars().count();
            if count >= width {
                EvalValue::present(s)
            } else {
                let padding: String = std::iter::repeat_n(pad_ch, width - count).collect();
                if name == "pad" {
                    EvalValue::present(format!("{padding}{s}"))
                } else {
                    EvalValue::present(format!("{s}{padding}"))
                }
            }
        }
        "left" => {
            let s = arg(0).text;
            let n = arg(1).text.trim().parse::<usize>().unwrap_or(0);
            EvalValue::present(s.chars().take(n).collect::<String>())
        }
        "right" => {
            let s = arg(0).text;
            let n = arg(1).text.trim().parse::<usize>().unwrap_or(0);
            let chars: Vec<char> = s.chars().collect();
            let start = chars.len().saturating_sub(n);
            EvalValue::present(chars[start..].iter().collect::<String>())
        }
        "len" => EvalValue::present(arg(0).text.chars().count().to_string()),
        "lower" => EvalValue::present(arg(0).text.to_lowercase()),
        "upper" => EvalValue::present(arg(0).text.to_uppercase()),
        "trim" => EvalValue::present(arg(0).text.trim().to_string()),
        "replace" => {
            let s = arg(0).text;
            let from = arg(1).text;
            let to = arg(2).text;
            if from.is_empty() {
                EvalValue::present(s)
            } else {
                EvalValue::present(s.replace(&from, &to))
            }
        }
        "strcmp" => {
            let eq = arg(0).text == arg(1).text;
            EvalValue {
                text: if eq { "1".into() } else { String::new() },
                present: eq,
            }
        }
        "stricmp" => {
            let eq = arg(0).text.eq_ignore_ascii_case(&arg(1).text);
            EvalValue {
                text: if eq { "1".into() } else { String::new() },
                present: eq,
            }
        }
        "strstr" => {
            let hay = arg(0).text;
            let needle = arg(1).text;
            match hay.find(&needle) {
                Some(idx) => EvalValue::present((idx + 1).to_string()),
                None => EvalValue::empty(),
            }
        }
        "add" => {
            let sum: i64 = (0..args.len())
                .filter_map(|i| arg(i).text.trim().parse::<i64>().ok())
                .sum();
            EvalValue::present(sum.to_string())
        }
        "sub" => {
            let a = arg(0).text.trim().parse::<i64>().unwrap_or(0);
            let b = arg(1).text.trim().parse::<i64>().unwrap_or(0);
            EvalValue::present((a - b).to_string())
        }
        "mul" => {
            let prod: i64 = (0..args.len())
                .filter_map(|i| arg(i).text.trim().parse::<i64>().ok())
                .product();
            EvalValue::present(prod.to_string())
        }
        "div" => {
            let a = arg(0).text.trim().parse::<i64>().unwrap_or(0);
            let b = arg(1).text.trim().parse::<i64>().unwrap_or(1);
            if b == 0 {
                EvalValue::empty()
            } else {
                EvalValue::present((a / b).to_string())
            }
        }
        "meta" => {
            let field = arg(0).text;
            let vals = track.tags.get_all(&field);
            if let Some(idx_str) = args.get(1).map(|n| eval_nodes(n, track).text) {
                let idx = idx_str.trim().parse::<usize>().unwrap_or(0);
                match vals.get(idx) {
                    Some(v) => EvalValue::present(v),
                    None => EvalValue::empty(),
                }
            } else if vals.is_empty() {
                EvalValue::empty()
            } else {
                EvalValue::present(vals.join(", "))
            }
        }
        "meta_sep" => {
            let field = arg(0).text;
            let sep = if args.len() > 1 { arg(1).text } else { ", ".into() };
            let vals = track.tags.get_all(&field);
            if vals.is_empty() {
                EvalValue::empty()
            } else {
                EvalValue::present(vals.join(&sep))
            }
        }
        "swapprefix" => {
            let s = arg(0).text;
            let prefixes: Vec<String> = if args.len() > 1 {
                (1..args.len()).map(|i| arg(i).text).collect()
            } else {
                vec!["A".into(), "The".into()]
            };
            for pref in prefixes {
                let needle = format!("{pref} ");
                if s.len() > needle.len() && s[..needle.len()].eq_ignore_ascii_case(&needle) {
                    let rest = &s[needle.len()..];
                    let orig_pref = &s[..pref.len()];
                    return EvalValue::present(format!("{rest}, {orig_pref}"));
                }
            }
            EvalValue::present(s)
        }
        "rgb" => {
            if args.len() >= 3 {
                let r = arg(0).text.trim().parse::<u8>().unwrap_or(255);
                let g = arg(1).text.trim().parse::<u8>().unwrap_or(255);
                let b = arg(2).text.trim().parse::<u8>().unwrap_or(255);
                EvalValue {
                    text: format!("{RGB_SENTINEL_START}{r},{g},{b}]"),
                    present: false,
                }
            } else {
                EvalValue {
                    text: RGB_SENTINEL_RESET.to_string(),
                    present: false,
                }
            }
        }
        _ => EvalValue::empty(),
    }
}

/// Library / Autoplaylist query engine supporting foobar2000 query syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryExpr {
    And(Box<QueryExpr>, Box<QueryExpr>),
    Or(Box<QueryExpr>, Box<QueryExpr>),
    Not(Box<QueryExpr>),
    FreeText(String),
    Has { field: String, value: String },
    Is { field: String, value: String },
    Greater { field: String, value: i64 },
    Less { field: String, value: i64 },
    Equal { field: String, value: i64 },
    Present { field: String },
    Missing { field: String },
}

impl QueryExpr {
    pub fn parse(input: &str) -> Result<Option<Self>, TitleFmtError> {
        let tokens = tokenize_query(input)?;
        if tokens.is_empty() {
            return Ok(None);
        }
        let mut idx = 0;
        let expr = parse_or(&tokens, &mut idx)?;
        if idx < tokens.len() {
            return Err(TitleFmtError::InvalidQuery(format!(
                "unexpected token '{}'",
                tokens[idx]
            )));
        }
        Ok(Some(expr))
    }

    pub fn matches(&self, track: &Track) -> bool {
        match self {
            QueryExpr::And(a, b) => a.matches(track) && b.matches(track),
            QueryExpr::Or(a, b) => a.matches(track) || b.matches(track),
            QueryExpr::Not(a) => !a.matches(track),
            QueryExpr::FreeText(q) => {
                let q = q.to_lowercase();
                let haystacks = [
                    resolve_field("artist", track).text,
                    resolve_field("album", track).text,
                    resolve_field("title", track).text,
                    resolve_field("genre", track).text,
                    track.path.to_string_lossy().into_owned(),
                ];
                haystacks.iter().any(|h| h.to_lowercase().contains(&q))
            }
            QueryExpr::Has { field, value } => {
                let v = eval_query_field(field, track);
                v.present && v.text.to_lowercase().contains(&value.to_lowercase())
            }
            QueryExpr::Is { field, value } => {
                let v = eval_query_field(field, track);
                v.present && v.text.eq_ignore_ascii_case(value)
            }
            QueryExpr::Greater { field, value } => {
                let v = eval_query_field(field, track);
                v.present && v.text.trim().parse::<i64>().is_ok_and(|n| n > *value)
            }
            QueryExpr::Less { field, value } => {
                let v = eval_query_field(field, track);
                v.present && v.text.trim().parse::<i64>().is_ok_and(|n| n < *value)
            }
            QueryExpr::Equal { field, value } => {
                let v = eval_query_field(field, track);
                v.present && v.text.trim().parse::<i64>().is_ok_and(|n| n == *value)
            }
            QueryExpr::Present { field } => eval_query_field(field, track).present,
            QueryExpr::Missing { field } => !eval_query_field(field, track).present,
        }
    }
}

fn eval_query_field(field: &str, track: &Track) -> EvalValue {
    let trimmed = field.trim();
    if trimmed.starts_with('%') && trimmed.ends_with('%') && trimmed.len() >= 2 {
        resolve_field(&trimmed[1..trimmed.len() - 1], track)
    } else {
        resolve_field(trimmed, track)
    }
}

fn tokenize_query(input: &str) -> Result<Vec<String>, TitleFmtError> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '(' || c == ')' {
            tokens.push(c.to_string());
            chars.next();
        } else if c == '"' {
            chars.next();
            let mut s = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '"' {
                    closed = true;
                    break;
                }
                s.push(ch);
            }
            if !closed {
                return Err(TitleFmtError::InvalidQuery("unterminated quote".into()));
            }
            tokens.push(s);
        } else {
            let mut s = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() || ch == '(' || ch == ')' {
                    break;
                }
                s.push(ch);
                chars.next();
            }
            tokens.push(s);
        }
    }
    Ok(tokens)
}

fn parse_or(tokens: &[String], idx: &mut usize) -> Result<QueryExpr, TitleFmtError> {
    let mut lhs = parse_and(tokens, idx)?;
    while tokens.get(*idx).is_some_and(|t| t == "OR") {
        *idx += 1;
        let rhs = parse_and(tokens, idx)?;
        lhs = QueryExpr::Or(Box::new(lhs), Box::new(rhs));
    }
    Ok(lhs)
}

fn parse_and(tokens: &[String], idx: &mut usize) -> Result<QueryExpr, TitleFmtError> {
    let mut lhs = parse_not(tokens, idx)?;
    while let Some(tok) = tokens.get(*idx) {
        if tok == "AND" {
            *idx += 1;
            let rhs = parse_not(tokens, idx)?;
            lhs = QueryExpr::And(Box::new(lhs), Box::new(rhs));
        } else if tok != "OR" && tok != ")" {
            // Implicit AND between adjacent terms
            let rhs = parse_not(tokens, idx)?;
            lhs = QueryExpr::And(Box::new(lhs), Box::new(rhs));
        } else {
            break;
        }
    }
    Ok(lhs)
}

fn parse_not(tokens: &[String], idx: &mut usize) -> Result<QueryExpr, TitleFmtError> {
    if tokens.get(*idx).is_some_and(|t| t == "NOT") {
        *idx += 1;
        let inner = parse_not(tokens, idx)?;
        return Ok(QueryExpr::Not(Box::new(inner)));
    }
    parse_primary(tokens, idx)
}

fn parse_primary(tokens: &[String], idx: &mut usize) -> Result<QueryExpr, TitleFmtError> {
    let tok = tokens
        .get(*idx)
        .ok_or_else(|| TitleFmtError::InvalidQuery("unexpected end of query".into()))?;
    if tok == "(" {
        *idx += 1;
        let expr = parse_or(tokens, idx)?;
        if tokens.get(*idx).map(String::as_str) != Some(")") {
            return Err(TitleFmtError::InvalidQuery("expected ')'".into()));
        }
        *idx += 1;
        return Ok(expr);
    }

    let field = tok.clone();
    *idx += 1;

    if let Some(op) = tokens.get(*idx).map(String::as_str) {
        match op {
            "PRESENT" => {
                *idx += 1;
                return Ok(QueryExpr::Present { field });
            }
            "MISSING" => {
                *idx += 1;
                return Ok(QueryExpr::Missing { field });
            }
            "IS" | "HAS" | "GREATER" | "LESS" | "EQUAL" => {
                *idx += 1;
                let val = tokens
                    .get(*idx)
                    .ok_or_else(|| TitleFmtError::InvalidQuery(format!("missing operand for {op}")))?
                    .clone();
                *idx += 1;
                return match op {
                    "IS" => Ok(QueryExpr::Is { field, value: val }),
                    "HAS" => Ok(QueryExpr::Has { field, value: val }),
                    "GREATER" => Ok(QueryExpr::Greater {
                        field,
                        value: val
                            .parse()
                            .map_err(|_| TitleFmtError::InvalidQuery("expected integer".into()))?,
                    }),
                    "LESS" => Ok(QueryExpr::Less {
                        field,
                        value: val
                            .parse()
                            .map_err(|_| TitleFmtError::InvalidQuery("expected integer".into()))?,
                    }),
                    "EQUAL" => Ok(QueryExpr::Equal {
                        field,
                        value: val
                            .parse()
                            .map_err(|_| TitleFmtError::InvalidQuery("expected integer".into()))?,
                    }),
                    _ => unreachable!(),
                };
            }
            _ => {}
        }
    }

    Ok(QueryExpr::FreeText(field))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_core::{AudioProperties, ReplayGainInfo, TagMap, TrackId};
    use std::path::PathBuf;

    fn sample_track() -> Track {
        let mut tags = TagMap::new();
        tags.add("ARTIST", "Pink Floyd");
        tags.add("ALBUM", "Wish You Were Here");
        tags.add("DATE", "1975");
        tags.add("TRACKNUMBER", "1");
        tags.add("TITLE", "Shine On You Crazy Diamond");
        tags.add("GENRE", "Progressive Rock");

        Track {
            id: TrackId(1),
            path: PathBuf::from("/music/Pink Floyd/01 - Shine On.flac"),
            subsong_index: None,
            start_ms: None,
            end_ms: None,
            file_size: 42_000_000,
            modified_unix_secs: 0,
            audio: AudioProperties {
                sample_rate: 44100,
                channels: 2,
                bit_depth: Some(16),
                bitrate_kbps: Some(900),
                duration_ms: 811_000,
                codec: "FLAC".into(),
            },
            replay_gain: ReplayGainInfo::default(),
            tags,
            rating: Some(5),
            play_count: 12,
            added_unix_secs: 1700000000,
            last_played_unix_secs: Some(1700001000),
        }
    }

    #[test]
    fn rgb_function_produces_styled_spans_and_plain_text() {
        let track = sample_track();
        let tf = TitleFormat::compile("$rgb(120,130,140)%artist%$rgb() - %title%").unwrap();
        assert_eq!(tf.evaluate(&track), "Pink Floyd - Shine On You Crazy Diamond");
        let spans = tf.evaluate_styled(&track);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text, "Pink Floyd");
        assert_eq!(spans[0].color, Some([120, 130, 140]));
        assert_eq!(spans[1].text, " - Shine On You Crazy Diamond");
        assert_eq!(spans[1].color, None);
    }

    #[test]
    fn evaluates_foobar_pattern_with_conditionals_and_quotes() {
        let track = sample_track();
        let tf = TitleFormat::compile("[%album artist% - ]['['%date%']' ]%album% / %tracknumber%. $if2(%title%,%filename%) '['%length%']'").unwrap();
        assert_eq!(
            tf.evaluate(&track),
            "Pink Floyd - [1975] Wish You Were Here / 01. Shine On You Crazy Diamond [13:31]"
        );
    }

    #[test]
    fn omits_conditional_when_tag_missing() {
        let mut track = sample_track();
        track.tags = TagMap::new();
        track.tags.add("ARTIST", "Boards of Canada");

        let tf = TitleFormat::compile("%artist% - ['['%date%']' ][%album% - ]$if2(%title%,%filename%)").unwrap();
        assert_eq!(
            tf.evaluate(&track),
            "Boards of Canada - 01 - Shine On"
        );
    }

    #[test]
    fn swapprefix_and_functions_work() {
        let mut track = sample_track();
        track.tags.set_single("ARTIST", "The Beatles");
        let tf = TitleFormat::compile("$swapprefix(%artist%) ($upper(%codec%))").unwrap();
        assert_eq!(tf.evaluate(&track), "Beatles, The (FLAC)");
    }

    #[test]
    fn query_engine_filters_tracks() {
        let track = sample_track();
        let q1 = QueryExpr::parse("%genre% HAS Rock AND %rating% GREATER 3").unwrap().unwrap();
        assert!(q1.matches(&track));

        let q2 = QueryExpr::parse("NOT %codec% IS MP3 AND (%date% IS 1975 OR %date% IS 1973)").unwrap().unwrap();
        assert!(q2.matches(&track));

        let q3 = QueryExpr::parse("%rating% LESS 4").unwrap().unwrap();
        assert!(!q3.matches(&track));
    }
}
