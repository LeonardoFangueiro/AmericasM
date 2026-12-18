//! FiveM's Lua ("CfxLua") accepts a few additions to plain Lua 5.4 that many resources use:
//!
//! - compound assignment: `x += 1`, `t.n -= 2`, `t[k] *= 3`, `/=`, `<<=`, `>>=`, `&=`, `|=`,
//!   and `^=` (which is bitwise xor in CfxLua, not power);
//! - safe navigation: `a?.b`, `a?[k]`, `a?:m()`, `f?()`; when the value before `?` is `nil` or
//!   `false`, the whole chain is that value instead of an error;
//! - `in` unpacking: `local a, b in t` is `local a, b = t.a, t.b`, also for assignments;
//! - set constructors: `{ .a, .b }` is `{ a = true, b = true }`;
//! - C-style block comments: `/* ... */`.
//!
//! [`rewrite_cfx_syntax`] turns these into plain Lua before the chunk is compiled. It parses the
//! chunk with a small recursive-descent parser that follows Lua's own grammar, so a construct is
//! only rewritten where Lua's parser would see it (never inside strings or comments). The output
//! never gains or loses a line break, so line numbers in errors stay exact. When the chunk does
//! not parse, the source is returned unchanged and Lua reports the error as usual.
//!
//! Two small helpers do the work at run time and are installed in every resource:
//! [`HELPERS_LUA`] defines `__am_sn` (safe navigation) and `__am_in` (`in` unpacking).

use std::borrow::Cow;

/// Lua source of the run-time helpers the rewritten code calls.
pub const HELPERS_LUA: &str = r#"
local select = select
function __am_sn(v, f, ...)
    if not v then return v end
    return f(v, ...)
end
function __am_in(t, ...)
    local n = select('#', ...)
    if n == 1 then return t[(...)] end
    local keys = { ... }
    local out = {}
    for i = 1, n do out[i] = t[keys[i]] end
    return table.unpack(out, 1, n)
end
"#;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Name,
    Keyword,
    Number,
    Str,
    Op,
    Eof,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
}

const KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in",
    "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

/// Operators, longest first so the lexer takes the longest match.
const OPS: &[&str] = &[
    "...", "<<=", ">>=", "..", "::", "==", "~=", "<=", ">=", "<<", ">>", "//", "+=", "-=", "*=",
    "/=", "&=", "|=", "^=", "+", "-", "*", "/", "%", "^", "#", "&", "~", "|", "<", ">", "=", "(",
    ")", "{", "}", "[", "]", ";", ":", ",", ".", "?",
];

const COMPOUND: &[(&str, &str)] = &[
    ("+=", "+"),
    ("-=", "-"),
    ("*=", "*"),
    ("/=", "/"),
    ("<<=", "<<"),
    (">>=", ">>"),
    ("&=", "&"),
    ("|=", "|"),
    ("^=", "~"),
];

const BINOPS: &[&str] = &[
    "+", "-", "*", "/", "//", "%", "^", "..", "==", "~=", "<", "<=", ">", ">=", "&", "|", "~",
    "<<", ">>", "and", "or",
];

struct Lexed {
    toks: Vec<Tok>,
    /// Byte ranges of `/* */` comments, to be blanked.
    c_comments: Vec<(usize, usize)>,
}

fn long_bracket_level(b: &[u8], i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'[') {
        return None;
    }
    let mut j = i + 1;
    while b.get(j) == Some(&b'=') {
        j += 1;
    }
    (b.get(j) == Some(&b'[')).then_some(j - i - 1)
}

fn skip_long_bracket(b: &[u8], from: usize, level: usize) -> Option<usize> {
    let mut i = from;
    while i < b.len() {
        if b[i] == b']' {
            let mut j = i + 1;
            while j < b.len() && b[j] == b'=' {
                j += 1;
            }
            if j - i - 1 == level && b.get(j) == Some(&b']') {
                return Some(j + 1);
            }
        }
        i += 1;
    }
    None
}

fn skip_short_string(b: &[u8], open: usize) -> Option<usize> {
    let q = b[open];
    let mut i = open + 1;
    while i < b.len() {
        match b[i] {
            c if c == q => return Some(i + 1),
            b'\\' => i += 2,
            b'\n' | b'\r' => return None,
            _ => i += 1,
        }
    }
    None
}

fn lex(src: &str) -> Option<Lexed> {
    let b = src.as_bytes();
    let mut toks = Vec::new();
    let mut c_comments = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            i = match long_bracket_level(b, i + 2) {
                Some(level) => skip_long_bracket(b, i + 4 + level, level)?,
                None => b[i..]
                    .iter()
                    .position(|&c| c == b'\n' || c == b'\r')
                    .map_or(b.len(), |n| i + n),
            };
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = src[i + 2..].find("*/").map(|n| i + 2 + n + 2)?;
            c_comments.push((i, end));
            i = end;
            continue;
        }
        let start = i;
        let kind;
        if c == b'['
            && let Some(level) = long_bracket_level(b, i)
        {
            i = skip_long_bracket(b, i + 2 + level, level)?;
            toks.push(Tok {
                kind: Kind::Str,
                start,
                end: i,
            });
            continue;
        }
        if c == b'"' || c == b'\'' {
            i = skip_short_string(b, i)?;
            kind = Kind::Str;
        } else if c == b'`' {
            // A hash literal (normally rewritten before this pass); it is a number.
            let n = b[i + 1..].iter().position(|&c| c == b'`' || c == b'\n')?;
            if b[i + 1 + n] != b'`' {
                return None;
            }
            i += n + 2;
            kind = Kind::Number;
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            i += 1;
            while i < b.len() {
                let d = b[i];
                let sign = (d == b'+' || d == b'-') && {
                    let hex = b[start..].starts_with(b"0x") || b[start..].starts_with(b"0X");
                    let prev = b[i - 1];
                    if hex {
                        matches!(prev, b'p' | b'P')
                    } else {
                        matches!(prev, b'e' | b'E')
                    }
                };
                if d.is_ascii_alphanumeric() || d == b'_' || d == b'.' || sign {
                    i += 1;
                } else {
                    break;
                }
            }
            kind = Kind::Number;
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                i += 1;
            }
            kind = if KEYWORDS.contains(&&src[start..i]) {
                Kind::Keyword
            } else {
                Kind::Name
            };
        } else {
            let op = OPS.iter().find(|op| b[i..].starts_with(op.as_bytes()))?;
            i += op.len();
            kind = Kind::Op;
        }
        toks.push(Tok {
            kind,
            start,
            end: i,
        });
    }
    toks.push(Tok {
        kind: Kind::Eof,
        start: b.len(),
        end: b.len(),
    });
    Some(Lexed { toks, c_comments })
}

/// One change to the source: replace `start..end` with `text` (an insertion when equal).
struct Edit {
    start: usize,
    end: usize,
    text: String,
    seq: usize,
}

struct Parser<'a> {
    src: &'a str,
    toks: Vec<Tok>,
    pos: usize,
    edits: Vec<Edit>,
    depth: usize,
}

type PResult<T> = Result<T, ()>;

const MAX_DEPTH: usize = 400;

impl<'a> Parser<'a> {
    fn tok(&self) -> Tok {
        self.toks[self.pos]
    }
    fn peek(&self, n: usize) -> Tok {
        self.toks[(self.pos + n).min(self.toks.len() - 1)]
    }
    fn text(&self, t: Tok) -> &'a str {
        &self.src[t.start..t.end]
    }
    fn is(&self, s: &str) -> bool {
        let t = self.tok();
        matches!(t.kind, Kind::Op | Kind::Keyword) && self.text(t) == s
    }
    fn is_at(&self, n: usize, s: &str) -> bool {
        let t = self.peek(n);
        matches!(t.kind, Kind::Op | Kind::Keyword) && self.text(t) == s
    }
    fn next(&mut self) -> Tok {
        let t = self.tok();
        if t.kind != Kind::Eof {
            self.pos += 1;
        }
        t
    }
    fn expect(&mut self, s: &str) -> PResult<Tok> {
        if self.is(s) { Ok(self.next()) } else { Err(()) }
    }
    fn test(&mut self, s: &str) -> bool {
        if self.is(s) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn name(&mut self) -> PResult<Tok> {
        if self.tok().kind == Kind::Name {
            Ok(self.next())
        } else {
            Err(())
        }
    }
    fn edit(&mut self, start: usize, end: usize, text: impl Into<String>) {
        let seq = self.edits.len();
        self.edits.push(Edit {
            start,
            end,
            text: text.into(),
            seq,
        });
    }
    fn enter(&mut self) -> PResult<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err(())
        } else {
            Ok(())
        }
    }

    fn block_follow(&self, with_until: bool) -> bool {
        let t = self.tok();
        match t.kind {
            Kind::Eof => true,
            Kind::Keyword => match self.text(t) {
                "else" | "elseif" | "end" => true,
                "until" => with_until,
                _ => false,
            },
            _ => false,
        }
    }

    fn block(&mut self) -> PResult<()> {
        self.enter()?;
        while !self.block_follow(true) {
            if self.is("return") {
                self.next();
                if !self.block_follow(true) && !self.is(";") {
                    self.exprlist()?;
                }
                self.test(";");
                break;
            }
            self.statement()?;
        }
        self.depth -= 1;
        Ok(())
    }

    fn statement(&mut self) -> PResult<()> {
        let t = self.tok();
        if t.kind == Kind::Keyword || (t.kind == Kind::Op && matches!(self.text(t), ";" | "::")) {
            match self.text(t) {
                ";" => {
                    self.next();
                }
                "if" => {
                    self.next();
                    self.expr()?;
                    self.expect("then")?;
                    self.block()?;
                    while self.is("elseif") {
                        self.next();
                        self.expr()?;
                        self.expect("then")?;
                        self.block()?;
                    }
                    if self.test("else") {
                        self.block()?;
                    }
                    self.expect("end")?;
                }
                "while" => {
                    self.next();
                    self.expr()?;
                    self.expect("do")?;
                    self.block()?;
                    self.expect("end")?;
                }
                "do" => {
                    self.next();
                    self.block()?;
                    self.expect("end")?;
                }
                "for" => {
                    self.next();
                    self.name()?;
                    if self.test("=") {
                        self.expr()?;
                        self.expect(",")?;
                        self.expr()?;
                        if self.test(",") {
                            self.expr()?;
                        }
                    } else {
                        while self.test(",") {
                            self.name()?;
                        }
                        self.expect("in")?;
                        self.exprlist()?;
                    }
                    self.expect("do")?;
                    self.block()?;
                    self.expect("end")?;
                }
                "repeat" => {
                    self.next();
                    self.block()?;
                    self.expect("until")?;
                    self.expr()?;
                }
                "function" => {
                    self.next();
                    self.name()?;
                    while self.test(".") {
                        self.name()?;
                    }
                    if self.test(":") {
                        self.name()?;
                    }
                    self.body()?;
                }
                "local" => {
                    self.next();
                    if self.test("function") {
                        self.name()?;
                        self.body()?;
                    } else {
                        self.local_stat()?;
                    }
                }
                "::" => {
                    self.next();
                    self.name()?;
                    self.expect("::")?;
                }
                "break" => {
                    self.next();
                }
                "goto" => {
                    self.next();
                    self.name()?;
                }
                _ => return Err(()),
            }
            return Ok(());
        }
        self.expr_stat()
    }

    fn local_stat(&mut self) -> PResult<()> {
        let mut names = Vec::new();
        loop {
            let n = self.name()?;
            names.push(self.text(n).to_owned());
            if self.test("<") {
                self.name()?;
                self.expect(">")?;
            }
            if !self.test(",") {
                break;
            }
        }
        if self.test("=") {
            self.exprlist()?;
        } else if self.is("in") {
            let kw = self.next();
            self.edit(kw.start, kw.end, "= __am_in(");
            self.suffixed_expr()?;
            let end = self.toks[self.pos - 1].end;
            let keys: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
            self.edit(end, end, format!(", {})", keys.join(", ")));
        }
        Ok(())
    }

    fn expr_stat(&mut self) -> PResult<()> {
        let first = self.suffixed_expr_info()?;
        if self.is("=") || self.is(",") || self.is("in") {
            let mut keys = vec![first.key];
            while self.test(",") {
                let more = self.suffixed_expr_info()?;
                keys.push(more.key);
            }
            if self.test("=") {
                self.exprlist()?;
            } else {
                let kw = self.expect("in")?;
                let keys: Option<Vec<String>> = keys.into_iter().collect();
                let keys = keys.ok_or(())?;
                self.edit(kw.start, kw.end, "= __am_in(");
                self.suffixed_expr()?;
                let end = self.toks[self.pos - 1].end;
                self.edit(end, end, format!(", {})", keys.join(", ")));
            }
            return Ok(());
        }
        let t = self.tok();
        if t.kind == Kind::Op
            && let Some(&(_, op)) = COMPOUND.iter().find(|(c, _)| *c == self.text(t))
        {
            self.next();
            return self.compound(first, t, op);
        }
        // A call statement; Lua itself checks that it really is a call.
        Ok(())
    }

    fn compound(&mut self, lhs: SuffixedInfo, op_tok: Tok, op: &str) -> PResult<()> {
        match lhs.last {
            LastPart::Name if lhs.single_name => {
                let name = &self.src[lhs.start..lhs.end];
                self.edit(op_tok.start, op_tok.end, format!("= {name} {op} ("));
                self.expr()?;
                let end = self.toks[self.pos - 1].end;
                self.edit(end, end, ")");
            }
            LastPart::Field { dot, name } => {
                let field = &self.src[name.start..name.end];
                self.edit(lhs.start, lhs.start, "do local __am_t = ");
                self.edit(
                    dot.start,
                    name.end,
                    format!("; __am_t.{field} = __am_t.{field} {op} ("),
                );
                self.edit(op_tok.start, op_tok.end, "");
                self.expr()?;
                let end = self.toks[self.pos - 1].end;
                self.edit(end, end, ") end");
            }
            LastPart::Index { open, close } => {
                self.edit(lhs.start, lhs.start, "do local __am_t, __am_k = ");
                self.edit(open.start, open.end, ", (");
                self.edit(
                    close.start,
                    close.end,
                    format!("); __am_t[__am_k] = __am_t[__am_k] {op} ("),
                );
                self.edit(op_tok.start, op_tok.end, "");
                self.expr()?;
                let end = self.toks[self.pos - 1].end;
                self.edit(end, end, ") end");
            }
            _ => return Err(()),
        }
        Ok(())
    }

    fn body(&mut self) -> PResult<()> {
        self.expect("(")?;
        if !self.is(")") {
            loop {
                if self.test("...") {
                    break;
                }
                self.name()?;
                if !self.test(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        self.block()?;
        self.expect("end")?;
        Ok(())
    }

    fn exprlist(&mut self) -> PResult<()> {
        self.expr()?;
        while self.test(",") {
            self.expr()?;
        }
        Ok(())
    }

    fn expr(&mut self) -> PResult<()> {
        self.enter()?;
        loop {
            while self.is("not") || self.is("-") || self.is("#") || self.is("~") {
                self.next();
            }
            self.simple_expr()?;
            let t = self.tok();
            if matches!(t.kind, Kind::Op | Kind::Keyword) && BINOPS.contains(&self.text(t)) {
                self.next();
                continue;
            }
            break;
        }
        self.depth -= 1;
        Ok(())
    }

    fn simple_expr(&mut self) -> PResult<()> {
        let t = self.tok();
        match t.kind {
            Kind::Number | Kind::Str => {
                self.next();
            }
            Kind::Keyword => match self.text(t) {
                "nil" | "true" | "false" => {
                    self.next();
                }
                "function" => {
                    self.next();
                    self.body()?;
                }
                _ => return Err(()),
            },
            Kind::Op => match self.text(t) {
                "..." => {
                    self.next();
                }
                "{" => self.constructor()?,
                _ => self.suffixed_expr()?,
            },
            Kind::Name => self.suffixed_expr()?,
            Kind::Eof => return Err(()),
        }
        Ok(())
    }

    fn constructor(&mut self) -> PResult<()> {
        self.expect("{")?;
        while !self.is("}") {
            if self.is("[") {
                self.next();
                self.expr()?;
                self.expect("]")?;
                self.expect("=")?;
                self.expr()?;
            } else if self.tok().kind == Kind::Name && self.is_at(1, "=") {
                self.next();
                self.next();
                self.expr()?;
            } else if self.is(".") && self.peek(1).kind == Kind::Name {
                // Set constructor: `.name` is `name = true`.
                let dot = self.next();
                let name = self.next();
                self.edit(dot.start, dot.end, "");
                self.edit(name.end, name.end, " = true");
            } else {
                self.expr()?;
            }
            if !self.test(",") && !self.test(";") {
                break;
            }
        }
        self.expect("}")?;
        Ok(())
    }

    fn suffixed_expr(&mut self) -> PResult<()> {
        self.suffixed_expr_info().map(|_| ())
    }

    fn call_args(&mut self) -> PResult<()> {
        let t = self.tok();
        match t.kind {
            Kind::Str => {
                self.next();
            }
            Kind::Op if self.text(t) == "{" => self.constructor()?,
            Kind::Op if self.text(t) == "(" => {
                self.next();
                if !self.is(")") {
                    self.exprlist()?;
                }
                self.expect(")")?;
            }
            _ => return Err(()),
        }
        Ok(())
    }

    /// Parses a suffixed expression and reports its shape (for assignments) while rewriting
    /// safe navigation inside it.
    fn suffixed_expr_info(&mut self) -> PResult<SuffixedInfo> {
        self.enter()?;
        let start_tok = self.tok();
        let mut last;
        if self.is("(") {
            self.next();
            self.expr()?;
            self.expect(")")?;
            last = LastPart::Paren;
        } else {
            self.name()?;
            last = LastPart::Name;
        }
        let mut parts = 0usize;
        let mut safe_marks: Vec<Tok> = Vec::new();
        loop {
            let mut safe = None;
            if self.is("?") {
                let next = self.peek(1);
                let ok = matches!(next.kind, Kind::Str)
                    || (next.kind == Kind::Op
                        && matches!(self.text(next), "." | "[" | ":" | "(" | "{"));
                if !ok {
                    return Err(());
                }
                safe = Some(self.next());
            }
            let t = self.tok();
            let txt = self.text(t);
            match (t.kind, txt) {
                (Kind::Op, ".") => {
                    let dot = self.next();
                    let name = self.name()?;
                    last = LastPart::Field { dot, name };
                }
                (Kind::Op, "[") => {
                    let open = self.next();
                    self.expr()?;
                    let close = self.expect("]")?;
                    last = LastPart::Index { open, close };
                }
                (Kind::Op, ":") => {
                    self.next();
                    self.name()?;
                    self.call_args()?;
                    last = LastPart::Call;
                }
                (Kind::Op, "(") | (Kind::Op, "{") | (Kind::Str, _) => {
                    // `f\n(x)` is a call in Lua 5.4 too; keep Lua's reading.
                    self.call_args()?;
                    last = LastPart::Call;
                }
                _ => break,
            }
            if let Some(q) = safe {
                safe_marks.push(q);
            }
            parts += 1;
        }
        let end = self.toks[self.pos - 1].end;
        if !safe_marks.is_empty() {
            // a?.b?.c  ->  __am_sn(a, function(__v) return __am_sn(__v.b, function(__v) return __v.c end) end)
            self.edit(start_tok.start, start_tok.start, "__am_sn(");
            let n = safe_marks.len();
            for (i, q) in safe_marks.iter().enumerate() {
                let more = if i + 1 < n { "__am_sn(" } else { "" };
                self.edit(q.start, q.end, format!(", function(__v) return {more}__v"));
            }
            self.edit(end, end, " end)".repeat(n));
            last = LastPart::Call;
        }
        self.depth -= 1;
        let key = match last {
            LastPart::Name if parts == 0 => Some(format!("\"{}\"", self.text(start_tok))),
            LastPart::Field { name, .. } => Some(format!("\"{}\"", self.text(name))),
            LastPart::Index { open, close } => {
                let inner = self.src[open.end..close.start].trim();
                inner.parse::<i64>().ok().map(|n| n.to_string())
            }
            _ => None,
        };
        Ok(SuffixedInfo {
            start: start_tok.start,
            end,
            single_name: parts == 0 && matches!(last, LastPart::Name),
            last,
            key,
        })
    }
}

#[derive(Clone, Copy)]
enum LastPart {
    Name,
    Paren,
    Call,
    Field { dot: Tok, name: Tok },
    Index { open: Tok, close: Tok },
}

struct SuffixedInfo {
    start: usize,
    end: usize,
    single_name: bool,
    last: LastPart,
    /// The key `in` unpacking reads for this target, as Lua source.
    key: Option<String>,
}

/// Blanks a `/* */` comment, keeping its line breaks.
fn blank(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\n' || c == '\r' { c } else { ' ' })
        .collect()
}

/// Rewrites CfxLua syntax into plain Lua 5.4; see the module docs.
pub fn rewrite_cfx_syntax(src: &str) -> Cow<'_, str> {
    let Some(lexed) = lex(src) else {
        return Cow::Borrowed(src);
    };
    let mut p = Parser {
        src,
        toks: lexed.toks,
        pos: 0,
        edits: Vec::new(),
        depth: 0,
    };
    if p.block().is_err() || p.tok().kind != Kind::Eof {
        return Cow::Borrowed(src);
    }
    let mut edits = p.edits;
    for (s, e) in lexed.c_comments {
        let seq = edits.len();
        edits.push(Edit {
            start: s,
            end: e,
            text: blank(&src[s..e]),
            seq,
        });
    }
    if edits.is_empty() {
        return Cow::Borrowed(src);
    }
    // Same position: insertions (closings of what ends here, then openings) before the
    // replacement of the token that starts here; otherwise in the order they were made, which
    // puts inner closings before outer ones.
    edits.sort_by_key(|e| (e.start, e.end > e.start, e.seq));
    let mut out = String::with_capacity(src.len() + edits.len() * 16);
    let mut copied = 0;
    for e in &edits {
        if e.start < copied {
            // Overlapping edits mean a parser bug; never emit broken code.
            return Cow::Borrowed(src);
        }
        out.push_str(&src[copied..e.start]);
        out.push_str(&e.text);
        copied = e.end;
    }
    out.push_str(&src[copied..]);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::rewrite_cfx_syntax as rw;

    #[test]
    fn plain_lua_is_unchanged() {
        for src in [
            "local a = 1\nprint(a <= 2, a >= 1, a ~= 3)",
            "for k, v in pairs(t) do print(k, v) end",
            "local s = 'x += 1' -- y -= 2\n",
            "t = { a = 1, [2] = 3, 4; f(x) }",
            "local x <const> = 5",
            "goto skip ::skip::",
            "a.b.c:d(1)('x'){y=2}",
            "local f = function(...) return ... end",
        ] {
            assert_eq!(rw(src), src, "{src}");
        }
    }

    #[test]
    fn compound_assignment_on_a_name() {
        assert_eq!(rw("x += 1"), "x = x + ( 1)");
        assert_eq!(rw("x -= a * b"), "x = x - ( a * b)");
        assert_eq!(rw("x ^= 3"), "x = x ~ ( 3)");
        assert_eq!(rw("x <<= 2\ny >>= 1"), "x = x << ( 2)\ny = y >> ( 1)");
        assert_eq!(
            rw("x ..= 'a'"),
            "x ..= 'a'",
            "not CfxLua; left for Lua to report"
        );
    }

    #[test]
    fn compound_assignment_on_fields_evaluates_the_table_once() {
        assert_eq!(
            rw("t.n += 1"),
            "do local __am_t = t; __am_t.n = __am_t.n + (  1) end"
        );
        assert_eq!(
            rw("a.b[f()] *= 2"),
            "do local __am_t, __am_k = a.b, (f()); __am_t[__am_k] = __am_t[__am_k] * (  2) end"
        );
    }

    #[test]
    fn compound_rhs_can_span_lines_and_nest() {
        assert_eq!(
            rw("x += f(function()\n y += 1\nend)\nprint(x)"),
            "x = x + ( f(function()\n y = y + ( 1)\nend))\nprint(x)"
        );
    }

    #[test]
    fn safe_navigation() {
        assert_eq!(
            rw("local v = a?.b"),
            "local v = __am_sn(a, function(__v) return __v.b end)"
        );
        assert_eq!(
            rw("local v = a?.b?.c"),
            "local v = __am_sn(a, function(__v) return __am_sn(__v.b, function(__v) return __v.c end) end)"
        );
        assert_eq!(
            rw("x = p?[1]"),
            "x = __am_sn(p, function(__v) return __v[1] end)"
        );
        assert_eq!(
            rw("o?:m(1)"),
            "__am_sn(o, function(__v) return __v:m(1) end)"
        );
    }

    #[test]
    fn in_unpacking() {
        assert_eq!(
            rw("local a, b in t"),
            "local a, b = __am_in( t, \"a\", \"b\")"
        );
        assert_eq!(rw("x, y.z in f()"), "x, y.z = __am_in( f(), \"x\", \"z\")");
        assert_eq!(rw("for k in pairs(t) do end"), "for k in pairs(t) do end");
    }

    #[test]
    fn set_constructor() {
        assert_eq!(rw("t = { .a, .b }"), "t = { a = true, b = true }");
    }

    #[test]
    fn c_comments_keep_lines() {
        assert_eq!(rw("a = 1 /* x\ny */ b = 2"), "a = 1     \n     b = 2");
    }

    #[test]
    fn strings_and_comments_are_not_rewritten() {
        let src = "print('a?.b', \"x += 1\", [[ y -= 2 ]]) -- z += 3";
        assert_eq!(rw(src), src);
    }

    #[test]
    fn broken_source_is_left_for_lua() {
        let src = "x += \nif then";
        assert_eq!(rw(src), src);
    }

    #[test]
    fn line_count_never_changes() {
        let src = "x += 1\nlocal a, b in t\nt = {\n.a,\n.b\n}\nv = a?.b\n/*\n*/\nt.n -= 1\n";
        let out = rw(src);
        assert_eq!(src.lines().count(), out.lines().count());
    }

    fn run(src: &str) -> mlua::Lua {
        let lua = mlua::Lua::new();
        lua.load(super::HELPERS_LUA).exec().unwrap();
        lua.load(&*rw(src))
            .exec()
            .unwrap_or_else(|e| panic!("{e}\n{}", rw(src)));
        lua
    }

    #[test]
    fn rewritten_code_behaves_like_cfxlua() {
        let lua = run(r#"
            local calls = 0
            local function key() calls = calls + 1; return "k" end
            t = { n = 1, k = 10, inner = { v = 5 } }
            t.n += 2
            t[key()] -= 3
            x = 7; x ^= 1
            cnt = calls
            nothing = nil
            r1 = nothing?.a?.b
            r2 = t?.inner?.v
            r3 = (false)?.x
            r4 = t.inner?.missing
            local p, k in t
            unpacked = { p, k }
            set = { .alpha, .beta }
            m = { get = function(self, a) return self.v + a, "two" end, v = 1 }
            ma, mb = m?:get(1)
        "#);
        let g = lua.globals();
        let t: mlua::Table = g.get("t").unwrap();
        assert_eq!(t.get::<i64>("n").unwrap(), 3);
        assert_eq!(t.get::<i64>("k").unwrap(), 7);
        assert_eq!(g.get::<i64>("cnt").unwrap(), 1, "the key is evaluated once");
        assert_eq!(g.get::<i64>("x").unwrap(), 6, "^= is xor");
        assert!(g.get::<mlua::Value>("r1").unwrap().is_nil());
        assert_eq!(g.get::<i64>("r2").unwrap(), 5);
        assert!(!g.get::<bool>("r3").unwrap());
        assert!(g.get::<mlua::Value>("r4").unwrap().is_nil());
        let u: mlua::Table = g.get("unpacked").unwrap();
        assert!(u.get::<mlua::Value>(1).unwrap().is_nil(), "t.p is nil");
        assert_eq!(u.get::<i64>(2).unwrap(), 7);
        let set: mlua::Table = g.get("set").unwrap();
        assert!(set.get::<bool>("alpha").unwrap() && set.get::<bool>("beta").unwrap());
        assert_eq!(g.get::<i64>("ma").unwrap(), 2);
        assert_eq!(g.get::<String>("mb").unwrap(), "two");
    }
}
