//! Fortran source analysis and trace instrumentation.
//! Fixed form (F77) and free form, COMMON, INCLUDE, implicit typing, modules, derived types.

use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Fixed-form statement width from compiler flags (72 unless widened; widest wins).
pub fn fixed_width(flags: &[String]) -> usize {
    let mut w = 72usize;
    let mut it = flags.iter().peekable();
    while let Some(f) = it.next() {
        let f = f.as_str();
        let v = if let Some(n) = f.strip_prefix("-ffixed-line-length").map(|n| n.trim_start_matches(['-', '='])) {
            match n {
                "none" | "0" => usize::MAX,
                _ => n.parse().unwrap_or(72),
            }
        } else if matches!(f, "-extend-source" | "-extend_source") {
            // ifort/ifx: optional width as next token
            match it.peek().and_then(|n| n.parse::<usize>().ok()) {
                Some(n) => {
                    it.next();
                    n
                }
                None => 132,
            }
        } else if let Some(n) = f.strip_prefix("-extend-source=").or_else(|| f.strip_prefix("-extend_source=")) {
            n.parse().unwrap_or(132)
        } else if matches!(f, "-132" | "-Mextend") {
            132
        } else {
            72
        };
        w = w.max(v);
    }
    w
}

/// Source lines with `;`-separated statements split onto their own lines.
pub fn src_lines(text: &str, form: Form) -> Vec<String> {
    let mut out = Vec::new();
    let mut q = None;
    for raw in text.lines() {
        q = split_semis(raw, form, q, &mut out);
    }
    out
}

/// Split one line at top-level `;`. `q` is the open quote carried from the previous line;
/// returns the quote still open at the end of this line.
fn split_semis(raw: &str, form: Form, q: Option<char>, out: &mut Vec<String>) -> Option<char> {
    let chars: Vec<char> = raw.chars().collect();
    let (prefix, body, indent, q): (String, String, String, Option<char>) = match form {
        Form::Fixed(w) => {
            let c0 = chars.first().copied().unwrap_or(' ');
            if matches!(c0, 'C' | 'c' | '*' | '!' | 'D' | 'd' | '#') || raw.trim().is_empty() {
                out.push(raw.to_string());
                return q;
            }
            if chars.iter().take(6).any(|&c| c == '\t') || chars.len() <= 6 {
                out.push(raw.to_string());
                return None;
            }
            let cont = chars[5] != ' ' && chars[5] != '0';
            let end = chars.len().min(w);
            (chars[..6].iter().collect(), chars[6..end].iter().collect(), "      ".into(), if cont { q } else { None })
        }
        Form::Free => {
            let t = raw.trim_start();
            // blank / comment lines may sit inside a continued string
            if t.is_empty() || t.starts_with('!') || (q.is_none() && t.starts_with('#')) {
                out.push(raw.to_string());
                return q;
            }
            let ind = &raw[..raw.len() - t.len()];
            (String::new(), raw.to_string(), ind.to_string(), q)
        }
    };
    let code_end = comment_pos(&body, q);
    let mut cuts = Vec::new();
    let mut q = q;
    for (i, c) in body[..code_end].char_indices() {
        match q {
            Some(qq) if c == qq => q = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => q = Some(c),
            None if c == ';' => cuts.push(i),
            None => {}
        }
    }
    let carry = match form {
        Form::Fixed(_) => q,
        Form::Free => q.filter(|_| body[..code_end].trim_end().ends_with('&')),
    };
    if cuts.is_empty() {
        out.push(raw.to_string());
        return carry;
    }
    let mut segs = Vec::new();
    let mut st = 0;
    for &c in &cuts {
        segs.push(&body[st..c]);
        st = c + 1;
    }
    let last = &body[st..];
    let mut first = true;
    for seg in segs.into_iter().chain(std::iter::once(last)) {
        if first {
            out.push(format!("{prefix}{}", seg.trim_end()));
            first = false;
        } else if !seg.trim().is_empty() {
            out.push(format!("{indent}{}", seg.trim()));
        }
    }
    carry
}

/// Source form; fixed form carries its statement width.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Form {
    Fixed(usize),
    Free,
}

pub fn form_of(p: &Path, width: usize) -> Form {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "f" | "for" | "ftn" | "f77" | "fpp" => Form::Fixed(width),
        _ => Form::Free,
    }
}

#[derive(Debug, Clone)]
pub struct Stmt {
    pub first: usize,
    pub last: usize,
    pub label: Option<String>,
    /// Upper-cased, blanks removed outside strings, comments stripped.
    pub ns: String,
}

struct Norm {
    ns: String,
    quote: Option<char>,
}

impl Norm {
    fn new() -> Self {
        Self { ns: String::new(), quote: None }
    }
    fn push(&mut self, s: &str) {
        for c in s.chars() {
            if let Some(q) = self.quote {
                self.ns.push(c);
                if c == q {
                    self.quote = None;
                }
                continue;
            }
            match c {
                '\'' | '"' => {
                    self.quote = Some(c);
                    self.ns.push(c);
                }
                '!' => return,
                c if c.is_whitespace() => {}
                c => self.ns.push(c.to_ascii_uppercase()),
            }
        }
    }
}

fn comment_pos(s: &str, mut q: Option<char>) -> usize {
    for (i, c) in s.char_indices() {
        match q {
            Some(qq) => {
                if c == qq {
                    q = None
                }
            }
            None => match c {
                '\'' | '"' => q = Some(c),
                '!' => return i,
                _ => {}
            },
        }
    }
    s.len()
}

pub fn statements(lines: &[String], form: Form) -> Vec<Stmt> {
    let mut out = Vec::new();
    let mut cur: Option<(Stmt, Norm, bool)> = None;
    let flush = |cur: &mut Option<(Stmt, Norm, bool)>, out: &mut Vec<Stmt>| {
        if let Some((mut st, n, _)) = cur.take() {
            st.ns = n.ns;
            if !st.ns.is_empty() {
                out.push(st);
            }
        }
    };
    for (i, raw) in lines.iter().enumerate() {
        match form {
            Form::Fixed(width) => {
                if raw.trim().is_empty() {
                    continue;
                }
                let c0 = raw.chars().next().unwrap();
                if matches!(c0, 'C' | 'c' | '*' | '!' | 'D' | 'd' | '#') {
                    continue;
                }
                let chars: Vec<char> = raw.chars().collect();
                let (label, cont, body): (String, bool, String) =
                    if let Some(tp) = chars.iter().take(6).position(|&c| c == '\t') {
                        let label: String = chars[..tp].iter().collect();
                        let rest: Vec<char> = chars[tp + 1..].to_vec();
                        if label.trim().is_empty()
                            && rest.first().map_or(false, |c| ('1'..='9').contains(c))
                        {
                            (String::new(), true, rest[1..].iter().collect())
                        } else {
                            (label, false, rest.iter().collect())
                        }
                    } else {
                        let line: Vec<char> = chars.into_iter().take(width).collect();
                        let label: String = line.iter().take(5).collect();
                        let c6 = line.get(5).copied().unwrap_or(' ');
                        let body: String = line.iter().skip(6).collect();
                        (label, c6 != ' ' && c6 != '0', body)
                    };
                if label.trim_start().starts_with('!') {
                    continue;
                }
                if cont {
                    if let Some((st, n, _)) = cur.as_mut() {
                        st.last = i;
                        n.push(&body);
                    }
                    continue;
                }
                flush(&mut cur, &mut out);
                let l = label.trim();
                let mut n = Norm::new();
                n.push(&body);
                cur = Some((
                    Stmt {
                        first: i,
                        last: i,
                        label: (!l.is_empty()).then(|| l.to_string()),
                        ns: String::new(),
                    },
                    n,
                    false,
                ));
            }
            Form::Free => {
                let in_cont = cur.as_ref().map_or(false, |c| c.2);
                let q = if in_cont { cur.as_ref().unwrap().1.quote } else { None };
                if !in_cont && raw.trim_start().starts_with('#') {
                    continue;
                }
                let end = comment_pos(raw, q);
                let mut code = raw[..end].trim_end();
                if code.trim().is_empty() {
                    continue;
                }
                let cont = code.ends_with('&');
                if cont {
                    code = &code[..code.len() - 1];
                }
                if in_cont {
                    let c = code.trim_start();
                    let c = c.strip_prefix('&').unwrap_or(c);
                    let (st, n, f) = cur.as_mut().unwrap();
                    st.last = i;
                    n.push(c);
                    *f = cont;
                } else {
                    flush(&mut cur, &mut out);
                    let c = code.trim_start();
                    let digits = c.chars().take_while(|ch| ch.is_ascii_digit()).count();
                    let (label, body) = if digits > 0
                        && digits <= 5
                        && c[digits..].starts_with(|ch: char| ch.is_whitespace())
                    {
                        (Some(c[..digits].to_string()), &c[digits..])
                    } else {
                        (None, c)
                    };
                    let mut n = Norm::new();
                    n.push(body);
                    cur = Some((Stmt { first: i, last: i, label, ns: String::new() }, n, cont));
                }
            }
        }
    }
    flush(&mut cur, &mut out);
    out
}

// ---------- small parsing helpers on normalized text ----------

fn match_paren(s: &str, open: usize) -> usize {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut q: Option<u8> = None;
    let mut i = open;
    while i < b.len() {
        let c = b[i];
        if let Some(qq) = q {
            if c == qq {
                q = None;
            }
        } else {
            match c {
                b'\'' | b'"' => q = Some(c),
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    b.len().saturating_sub(1)
}

fn split_top(s: &str, sep: u8) -> Vec<&str> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut q: Option<u8> = None;
    let mut st = 0;
    for (i, &c) in b.iter().enumerate() {
        if let Some(qq) = q {
            if c == qq {
                q = None;
            }
            continue;
        }
        match c {
            b'\'' | b'"' => q = Some(c),
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            _ if c == sep && depth == 0 => {
                out.push(&s[st..i]);
                st = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[st..]);
    out
}

fn has_top_eq(s: &str) -> bool {
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut q: Option<u8> = None;
    for i in 0..b.len() {
        let c = b[i];
        if let Some(qq) = q {
            if c == qq {
                q = None;
            }
            continue;
        }
        match c {
            b'\'' | b'"' => q = Some(c),
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'=' if depth == 0 => {
                let prev = if i > 0 { b[i - 1] } else { 0 };
                let next = b.get(i + 1).copied().unwrap_or(0);
                if next != b'=' && next != b'>' && !matches!(prev, b'=' | b'/' | b'<' | b'>') {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn ident(s: &str) -> &str {
    let n = s
        .bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'$')
        .count();
    &s[..n]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ty {
    Int,
    Real,
    Cplx,
    Log,
    Char,
    Derived(String),
    Class,
}

fn type_spec(s: &str) -> Option<(Ty, usize)> {
    const T: [(&str, u8); 8] = [
        ("DOUBLEPRECISION", 1),
        ("DOUBLECOMPLEX", 2),
        ("INTEGER", 0),
        ("REAL", 1),
        ("COMPLEX", 2),
        ("LOGICAL", 3),
        ("CHARACTER", 4),
        ("BYTE", 0),
    ];
    let b = s.as_bytes();
    for (k, c) in T {
        if s.starts_with(k) {
            let mut n = k.len();
            if n < b.len() && b[n] == b'*' {
                n += 1;
                if n < b.len() && b[n] == b'(' {
                    n = match_paren(s, n) + 1;
                } else {
                    while n < b.len() && b[n].is_ascii_digit() {
                        n += 1;
                    }
                }
            } else if n < b.len() && b[n] == b'(' {
                n = match_paren(s, n) + 1;
            }
            let ty = match c {
                0 => Ty::Int,
                1 => Ty::Real,
                2 => Ty::Cplx,
                3 => Ty::Log,
                _ => Ty::Char,
            };
            return Some((ty, n.min(s.len())));
        }
    }
    for k in ["TYPE(", "CLASS("] {
        if s.starts_with(k) {
            let close = match_paren(s, k.len() - 1);
            let inner = &s[k.len()..close.max(k.len())];
            let ty = if k == "TYPE(" { Ty::Derived(ident(inner).to_string()) } else { Ty::Class };
            return Some((ty, (close + 1).min(s.len())));
        }
    }
    None
}

// ---------- declarations ----------

#[derive(Debug, Default, Clone)]
pub struct Decl {
    ty: Option<Ty>,
    dims: Option<String>,
    intent_out: bool,
    alloc: bool,
    pointer: bool,
    optional: bool,
    external: bool,
    param: bool,
    /// PRIVATE / PUBLIC attribute, if given
    private: Option<bool>,
}

struct Entity {
    name: String,
    decl: Decl,
    init: Option<String>,
}

fn parse_entity(e: &str) -> (String, Option<String>, Option<String>) {
    let name = ident(e).to_string();
    let mut rest = &e[name.len()..];
    let mut dims = None;
    if rest.starts_with('(') {
        let c = match_paren(rest, 0);
        dims = Some(rest[1..c].to_string());
        rest = &rest[c + 1..];
    }
    let init = rest.find('=').map(|p| rest[p + 1..].trim_start_matches('>').to_string());
    (name, dims, init)
}

/// Parse a type declaration statement into entities.
fn parse_typedecl(ns: &str) -> Option<Vec<Entity>> {
    let (ty, n) = type_spec(ns)?;
    let rest = &ns[n..];
    let (attrs, ents) = if let Some(r) = rest.strip_prefix(',') {
        match r.find("::") {
            Some(p) => (&r[..p], &r[p + 2..]),
            None => (r, ""),
        }
    } else {
        ("", rest.strip_prefix("::").unwrap_or(rest))
    };
    let mut base = Decl { ty: Some(ty), ..Default::default() };
    for a in split_top(attrs, b',') {
        if let Some(d) = a.strip_prefix("DIMENSION(") {
            base.dims = Some(d[..d.len().saturating_sub(1)].to_string());
        } else if a == "INTENT(OUT)" {
            base.intent_out = true;
        } else if a == "ALLOCATABLE" {
            base.alloc = true;
        } else if a == "POINTER" {
            base.pointer = true;
        } else if a == "OPTIONAL" {
            base.optional = true;
        } else if a == "PARAMETER" {
            base.param = true;
        } else if a == "EXTERNAL" {
            base.external = true;
        } else if a == "PRIVATE" || a == "PUBLIC" {
            base.private = Some(a == "PRIVATE");
        }
    }
    let mut out = Vec::new();
    for e in split_top(ents, b',') {
        let (name, dims, init) = parse_entity(e);
        if name.is_empty() {
            continue;
        }
        let mut d = base.clone();
        if dims.is_some() {
            d.dims = dims;
        }
        out.push(Entity { name, decl: d, init });
    }
    Some(out)
}

fn merge(dst: &mut Decl, src: &Decl) {
    if src.ty.is_some() {
        dst.ty = src.ty.clone();
    }
    if src.dims.is_some() {
        dst.dims = src.dims.clone();
    }
    dst.intent_out |= src.intent_out;
    dst.alloc |= src.alloc;
    dst.pointer |= src.pointer;
    dst.optional |= src.optional;
    dst.external |= src.external;
    dst.param |= src.param;
    if src.private.is_some() {
        dst.private = src.private;
    }
}

// ---------- program units ----------

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Program,
    Module,
    /// named after its ancestor module
    Submod,
    Sub,
    Func,
    Other,
}

#[derive(Debug, Clone)]
enum Ret {
    Plain(String),
    If { cond: String, alt: String },
}

#[derive(Debug, Clone)]
struct UseStmt {
    module: String,
    only: bool,
    map: Vec<(String, String)>,
    /// host association: PRIVATE entities visible
    host: bool,
}

#[derive(Debug, Clone, Default)]
struct TypeDef {
    ext: Option<String>,
    comps: Vec<(String, Decl)>,
    /// defining module (PRIVATE components visible only there)
    module: Option<String>,
}

type TypeDefs = HashMap<String, TypeDef>;

#[derive(Debug)]
struct Unit {
    id: usize,
    parent: Option<usize>,
    kind: Kind,
    name: String,
    args: Vec<String>,
    result: Option<String>,
    header_ty: Option<Ty>,
    pure_: bool,
    header: Option<usize>,
    anchor: Option<usize>,
    implicit_seen: bool,
    first_exec: Option<usize>,
    contains: Option<usize>,
    end: Option<usize>,
    /// RETURN statements with names shadowed by enclosing BLOCK / ASSOCIATE
    returns: Vec<(usize, Ret, Vec<String>)>,
    entries: Vec<(usize, String, Vec<String>)>,
    decls: HashMap<String, Decl>,
    implicit: Vec<Option<Ty>>,
    commons: Vec<(String, String)>,
    params: HashMap<String, i64>,
    uses: Vec<UseStmt>,
    in_spec: bool,
    func_like: HashSet<String>,
    idents: HashSet<String>,
    access: HashMap<String, bool>,
    default_private: bool,
    /// separate module procedure (MODULE SUBROUTINE/FUNCTION)
    sep: bool,
    /// open BLOCK / ASSOCIATE / SELECT constructs: (is BLOCK, local names)
    constructs: Vec<(bool, Vec<String>)>,
}

fn default_implicit() -> Vec<Option<Ty>> {
    (b'A'..=b'Z').map(|c| Some(if (b'I'..=b'N').contains(&c) { Ty::Int } else { Ty::Real })).collect()
}

impl Unit {
    fn new(id: usize, parent: Option<usize>, kind: Kind, name: String, header: Option<usize>) -> Self {
        Unit {
            id,
            parent,
            kind,
            name,
            args: vec![],
            result: None,
            header_ty: None,
            pure_: false,
            header,
            anchor: header,
            implicit_seen: false,
            first_exec: None,
            contains: None,
            end: None,
            returns: vec![],
            entries: vec![],
            decls: HashMap::new(),
            implicit: default_implicit(),
            commons: vec![],
            params: HashMap::new(),
            uses: vec![],
            in_spec: true,
            func_like: HashSet::new(),
            idents: HashSet::new(),
            access: HashMap::new(),
            default_private: false,
            sep: false,
            constructs: vec![],
        }
    }

    fn decl(&mut self, n: &str) -> &mut Decl {
        self.decls.entry(n.to_string()).or_default()
    }

    fn ty_of(&self, n: &str) -> Option<Ty> {
        if let Some(t) = self.decls.get(n).and_then(|d| d.ty.clone()) {
            return Some(t);
        }
        let c = n.bytes().next()?;
        if c.is_ascii_uppercase() {
            self.implicit[(c - b'A') as usize].clone()
        } else {
            None
        }
    }

    fn has_dims(&self, n: &str) -> bool {
        self.decls.get(n).map_or(false, |d| d.dims.is_some())
    }

    fn knows(&self, n: &str) -> bool {
        self.decls.contains_key(n) || self.args.iter().any(|a| a == n) || self.commons.iter().any(|c| c.1 == n)
    }
}

struct Header {
    kind: Kind,
    name: String,
    args: Vec<String>,
    result: Option<String>,
    ty: Option<Ty>,
    pure_: bool,
    sep: bool,
}

fn parse_args(after: &str) -> (Vec<String>, usize) {
    if !after.starts_with('(') {
        return (vec![], 0);
    }
    let close = match_paren(after, 0);
    let args = split_top(&after[1..close], b',')
        .into_iter()
        .map(|a| a.to_string())
        .filter(|a| !a.is_empty())
        .collect();
    (args, close + 1)
}

fn parse_header(ns: &str) -> Option<Header> {
    if has_top_eq(ns) {
        return None;
    }
    let h = |kind, name: &str| Header {
        kind,
        name: name.to_string(),
        args: vec![],
        result: None,
        ty: None,
        pure_: false,
        sep: false,
    };
    if let Some(r) = ns.strip_prefix("PROGRAM") {
        return Some(h(Kind::Program, ident(r)));
    }
    if ns.starts_with("BLOCKDATA") {
        return Some(h(Kind::Other, "BLOCKDATA"));
    }
    if let Some(r) = ns.strip_prefix("SUBMODULE(") {
        return Some(h(Kind::Submod, ident(r)));
    }
    if let Some(r) = ns.strip_prefix("MODULEPROCEDURE") {
        return Some(h(Kind::Other, ident(r)));
    }
    let mut s = ns;
    let mut ty = None;
    let mut pure_ = false;
    let mut sep = false;
    'outer: loop {
        for kw in ["RECURSIVE", "NON_RECURSIVE", "PURE", "IMPURE", "ELEMENTAL", "MODULE"] {
            if let Some(r) = s.strip_prefix(kw) {
                if kw == "PURE" || kw == "ELEMENTAL" {
                    pure_ = true;
                }
                if kw == "IMPURE" {
                    pure_ = false;
                }
                if kw == "MODULE" {
                    sep = true;
                }
                s = r;
                continue 'outer;
            }
        }
        if ty.is_none() {
            if let Some((t, n)) = type_spec(s) {
                if n > 0 && n < s.len() {
                    ty = Some(t);
                    s = &s[n..];
                    continue;
                }
            }
        }
        break;
    }
    let (kind, rest) = if let Some(r) = s.strip_prefix("SUBROUTINE") {
        (Kind::Sub, r)
    } else if let Some(r) = s.strip_prefix("FUNCTION") {
        (Kind::Func, r)
    } else if let Some(r) = ns.strip_prefix("MODULE") {
        return Some(h(Kind::Module, ident(r)));
    } else {
        return None;
    };
    let name = ident(rest);
    if name.is_empty() {
        return None;
    }
    let after = &rest[name.len()..];
    if kind == Kind::Func && !after.starts_with('(') {
        return None;
    }
    let (args, used) = parse_args(after);
    let tail = &after[used..];
    let result = tail.find("RESULT(").map(|p| ident(&tail[p + 7..]).to_string());
    Some(Header { kind, name: name.to_string(), args, result, ty, pure_, sep })
}

fn is_unit_end(ns: &str) -> bool {
    ns == "END"
        || [
            "ENDSUBROUTINE",
            "ENDFUNCTION",
            "ENDPROGRAM",
            "ENDMODULE",
            "ENDSUBMODULE",
            "ENDBLOCKDATA",
            "ENDPROCEDURE",
        ]
        .iter()
        .any(|k| ns.starts_with(k))
}

fn is_iface_start(ns: &str) -> bool {
    (ns.starts_with("INTERFACE") || ns.starts_with("ABSTRACTINTERFACE")) && !has_top_eq(ns)
}

fn is_type_def(ns: &str) -> bool {
    ns.starts_with("TYPE") && !ns.starts_with("TYPE(") && !ns.starts_with("TYPEIS") && !has_top_eq(ns)
}

fn type_def_head(ns: &str) -> (String, Option<String>) {
    let r = &ns[4..];
    let name = match r.find("::") {
        Some(p) => ident(&r[p + 2..]),
        None => ident(r.trim_start_matches(',')),
    };
    let ext = r.find("EXTENDS(").map(|p| ident(&r[p + 8..]).to_string());
    (name.to_string(), ext)
}

const SPEC_KW: &[&str] = &[
    "IMPLICIT", "INTEGER", "REAL", "DOUBLEPRECISION", "DOUBLECOMPLEX", "COMPLEX", "LOGICAL",
    "CHARACTER", "BYTE", "DIMENSION", "COMMON", "PARAMETER", "EXTERNAL", "INTRINSIC", "SAVE",
    "EQUIVALENCE", "USE", "INCLUDE", "TYPE(", "CLASS(", "NAMELIST", "PROCEDURE", "ALLOCATABLE",
    "POINTER", "TARGET", "OPTIONAL", "INTENT", "PUBLIC", "PRIVATE", "VALUE", "VOLATILE",
    "ASYNCHRONOUS", "PROTECTED", "CONTIGUOUS", "IMPORT", "ENUM", "GENERIC", "SEQUENCE",
    "AUTOMATIC", "STATIC", "BIND(",
];

enum Class {
    Spec,
    Neutral,
    StmtFunc,
    Exec,
}

fn classify(ns: &str, u: &Unit) -> Class {
    if ns.starts_with("FORMAT(") || ns.starts_with("ENTRY") {
        return Class::Neutral;
    }
    if has_top_eq(ns) && !ns.contains("::") {
        let name = ident(ns);
        if !name.is_empty() && ns[name.len()..].starts_with('(') {
            let close = match_paren(ns, name.len());
            if ns[close + 1..].starts_with('=') && !u.has_dims(name) && !u.args.iter().any(|a| a == name) {
                return Class::StmtFunc;
            }
        }
        return Class::Exec;
    }
    if ns.starts_with("DATA") {
        return Class::Neutral;
    }
    if SPEC_KW.iter().any(|k| ns.starts_with(k)) {
        return Class::Spec;
    }
    Class::Exec
}

fn names_after(rest: &str) -> Vec<String> {
    let rest = rest.strip_prefix("::").unwrap_or(rest);
    split_top(rest, b',').into_iter().map(|e| ident(e).to_string()).filter(|n| !n.is_empty()).collect()
}

struct Ctx<'a> {
    dir: PathBuf,
    incdirs: &'a [PathBuf],
    form: Form,
    depth: usize,
}

fn parse_use(ns: &str) -> Option<UseStmt> {
    let r = ns.strip_prefix("USE")?;
    if r.starts_with(",INTRINSIC") {
        return None;
    }
    let r = r.strip_prefix(",NON_INTRINSIC").unwrap_or(r);
    let r = r.strip_prefix("::").unwrap_or(r);
    let module = ident(r).to_string();
    if module.is_empty() {
        return None;
    }
    let rest = &r[module.len()..];
    let (only, list) = if let Some(l) = rest.strip_prefix(",ONLY:") {
        (true, l)
    } else {
        (false, rest.strip_prefix(',').unwrap_or(""))
    };
    let mut map = Vec::new();
    for item in split_top(list, b',') {
        if item.starts_with("OPERATOR(") || item.starts_with("ASSIGNMENT(") || item.is_empty() {
            continue;
        }
        match item.split_once("=>") {
            Some((l, r)) => map.push((l.to_string(), r.to_string())),
            None => map.push((item.to_string(), item.to_string())),
        }
    }
    Some(UseStmt { module, only, map, host: false })
}

/// Apply a specification statement. Returns true if it contained IMPLICIT.
fn apply_spec(u: &mut Unit, ns: &str, ctx: &Ctx) -> bool {
    if let Some(rest) = ns.strip_prefix("IMPLICIT") {
        if rest.starts_with("NONE") {
            u.implicit = vec![None; 26];
            return true;
        }
        for item in split_top(rest, b',') {
            if !item.ends_with(')') {
                continue;
            }
            let b = item.as_bytes();
            let mut depth = 0;
            let mut open = 0;
            for i in (0..b.len()).rev() {
                match b[i] {
                    b')' => depth += 1,
                    b'(' => {
                        depth -= 1;
                        if depth == 0 {
                            open = i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let ty = type_spec(&item[..open]).map(|t| t.0);
            for r in item[open + 1..item.len() - 1].split(',') {
                let r: Vec<u8> = r.bytes().filter(|c| c.is_ascii_uppercase()).collect();
                if r.is_empty() {
                    continue;
                }
                let (a, z) = (r[0], *r.last().unwrap());
                for c in a..=z {
                    u.implicit[(c - b'A') as usize] = ty.clone();
                }
            }
        }
        return true;
    }
    if let Some(us) = parse_use(ns) {
        u.uses.push(us);
        return false;
    }
    if let Some(ents) = parse_typedecl(ns) {
        for e in ents {
            if e.decl.param {
                if let Some(v) = e.init.as_deref().and_then(|v| v.parse::<i64>().ok()) {
                    u.params.insert(e.name.clone(), v);
                }
            }
            let d = u.decl(&e.name);
            merge(d, &e.decl);
        }
        return false;
    }
    if let Some(rest) = ns.strip_prefix("DIMENSION") {
        let rest = rest.strip_prefix("::").unwrap_or(rest);
        for e in split_top(rest, b',') {
            let (name, dims, _) = parse_entity(e);
            if !name.is_empty() && dims.is_some() {
                u.decl(&name).dims = dims;
            }
        }
        return false;
    }
    if let Some(rest) = ns.strip_prefix("COMMON") {
        let b = rest.as_bytes();
        let mut i = 0;
        let mut blk = String::new();
        while i < b.len() {
            if b[i] == b'/' {
                let j = rest[i + 1..].find('/').map(|p| p + i + 1).unwrap_or(b.len());
                blk = rest[i + 1..j].to_string();
                i = j + 1;
                continue;
            }
            let mut depth = 0;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    b'/' if depth == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            for e in split_top(&rest[i..j], b',') {
                let (name, dims, _) = parse_entity(e);
                if name.is_empty() {
                    continue;
                }
                if dims.is_some() {
                    u.decl(&name).dims = dims;
                }
                u.commons.push((blk.clone(), name));
            }
            i = j;
        }
        return false;
    }
    if let Some(rest) = ns.strip_prefix("PARAMETER(") {
        let inner = &rest[..rest.len().saturating_sub(1)];
        for item in split_top(inner, b',') {
            if let Some(p) = item.find('=') {
                let name = item[..p].to_string();
                if let Ok(v) = item[p + 1..].parse::<i64>() {
                    u.params.insert(name.clone(), v);
                }
                u.decl(&name).param = true;
            }
        }
        return false;
    }
    if let Some(rest) = ns.strip_prefix("EXTERNAL") {
        for n in names_after(rest) {
            u.decl(&n).external = true;
        }
        return false;
    }
    // procedure (pointer) declarations: never data
    if let Some(rest) = ns.strip_prefix("PROCEDURE") {
        let rest = if rest.starts_with('(') { &rest[match_paren(rest, 0) + 1..] } else { rest };
        let ents = rest.find("::").map_or(rest, |p| &rest[p + 2..]);
        for e in split_top(ents, b',') {
            let n = ident(e);
            if !n.is_empty() {
                u.decl(n).external = true;
            }
        }
        return false;
    }
    for (kw, p) in [("PRIVATE", true), ("PUBLIC", false)] {
        if let Some(rest) = ns.strip_prefix(kw) {
            let rest = rest.strip_prefix("::").unwrap_or(rest);
            if rest.is_empty() {
                u.default_private = p;
            }
            for n in names_after(rest) {
                u.access.insert(n, p);
            }
            return false;
        }
    }
    if let Some(rest) = ns.strip_prefix("INTENT(") {
        let c = rest.find(')').unwrap_or(0);
        let out = &rest[..c] == "OUT";
        for n in names_after(&rest[c + 1..]) {
            u.decl(&n).intent_out |= out;
        }
        return false;
    }
    for kw in ["ALLOCATABLE", "POINTER", "OPTIONAL"] {
        if let Some(rest) = ns.strip_prefix(kw) {
            for e in split_top(rest.strip_prefix("::").unwrap_or(rest), b',') {
                let (n, dims, _) = parse_entity(e);
                if n.is_empty() {
                    continue;
                }
                let d = u.decl(&n);
                match kw {
                    "ALLOCATABLE" => d.alloc = true,
                    "POINTER" => d.pointer = true,
                    _ => d.optional = true,
                }
                if dims.is_some() {
                    d.dims = dims;
                }
            }
            return false;
        }
    }
    if let Some(rest) = ns.strip_prefix("INCLUDE") {
        let q = rest.chars().next().unwrap_or('\'');
        let name: String = rest.chars().skip(1).take_while(|&c| c != q).collect();
        if ctx.depth > 8 || name.is_empty() {
            return false;
        }
        let cands = std::iter::once(ctx.dir.join(&name)).chain(ctx.incdirs.iter().map(|d| d.join(&name)));
        for p in cands {
            if let Ok(text) = std::fs::read(&p) {
                let text = String::from_utf8_lossy(&text);
                let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                let form = match ext.as_str() {
                    "f" | "for" | "f77" | "ftn" => Form::Fixed(width_of(ctx.form)),
                    "f90" | "f95" | "f03" | "f08" => Form::Free,
                    _ => ctx.form,
                };
                let lines = src_lines(&text, form);
                let sub = Ctx {
                    dir: p.parent().map(Path::to_path_buf).unwrap_or_default(),
                    incdirs: ctx.incdirs,
                    form,
                    depth: ctx.depth + 1,
                };
                let mut imp = false;
                for st in statements(&lines, form) {
                    if let Class::Spec = classify(&st.ns, u) {
                        imp |= apply_spec(u, &st.ns, &sub);
                    }
                }
                return imp;
            }
        }
    }
    false
}

/// Track BLOCK / ASSOCIATE / SELECT constructs and the names they introduce.
fn scan_construct(u: &mut Unit, ns: &str) {
    let id = ident(ns);
    let body = match ns[id.len()..].strip_prefix(':') {
        Some(r) if !id.is_empty() && !r.starts_with(':') => r,
        _ => ns,
    };
    if body == "BLOCK" {
        u.constructs.push((true, vec![]));
    } else if let Some(kw) = ["ASSOCIATE(", "SELECTTYPE(", "SELECTRANK("].iter().find(|k| body.starts_with(**k)) {
        let open = kw.len() - 1;
        let inner = &body[open + 1..match_paren(body, open).max(open + 1)];
        let names = split_top(inner, b',').into_iter().filter_map(|a| a.split_once("=>").map(|x| x.0.to_string())).collect();
        u.constructs.push((false, names));
    } else if body.starts_with("SELECTCASE(") {
        u.constructs.push((false, vec![]));
    } else if (ns.starts_with("ENDBLOCK") && !ns.starts_with("ENDBLOCKDATA")) || ns.starts_with("ENDASSOCIATE") || ns.starts_with("ENDSELECT") {
        u.constructs.pop();
    } else if matches!(u.constructs.last(), Some((true, _))) && (!has_top_eq(ns) || ns.contains("::")) {
        if let Some(ents) = parse_typedecl(ns) {
            u.constructs.last_mut().unwrap().1.extend(ents.into_iter().map(|e| e.name));
        }
    }
}

fn scan_exec(u: &mut Unit, si: usize, ns: &str) {
    let alt_ok = |r: &str| r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    scan_construct(u, ns);
    let shadow: Vec<String> = u.constructs.iter().flat_map(|c| c.1.iter().cloned()).collect();
    if !has_top_eq(ns) {
        if let Some(r) = ns.strip_prefix("RETURN") {
            if alt_ok(r) {
                u.returns.push((si, Ret::Plain(r.to_string()), shadow));
            }
        } else if ns.starts_with("IF(") {
            let c = match_paren(ns, 2);
            if let Some(r) = ns[c + 1..].strip_prefix("RETURN") {
                if alt_ok(r) {
                    u.returns.push((si, Ret::If { cond: ns[3..c].to_string(), alt: r.to_string() }, shadow));
                }
            }
        } else if let Some(r) = ns.strip_prefix("ENTRY") {
            let name = ident(r);
            if !name.is_empty() {
                let (args, _) = parse_args(&r[name.len()..]);
                u.entries.push((si, name.to_string(), args));
            }
            return;
        }
    }
    let b = ns.as_bytes();
    let mut q: Option<u8> = None;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if let Some(qq) = q {
            if c == qq {
                q = None;
            }
            i += 1;
            continue;
        }
        if c == b'\'' || c == b'"' {
            q = Some(c);
            i += 1;
            continue;
        }
        let prev_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'.');
        if c.is_ascii_alphabetic() && prev_ok {
            let id = ident(&ns[i..]);
            let end = i + id.len();
            // skip operators like .AND. and kind suffixes
            if !(end < b.len() && b[end] == b'.' && i > 0 && b[i - 1] == b'.') {
                u.idents.insert(id.to_string());
                if end < b.len() && b[end] == b'(' {
                    u.func_like.insert(id.to_string());
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }
    if let Some(r) = ns.strip_prefix("CALL") {
        u.func_like.insert(ident(r).to_string());
    }
}

struct Analysis {
    stmts: Vec<Stmt>,
    units: Vec<Unit>,
    types: TypeDefs,
}

fn analyze(lines: &[String], form: Form, ctx: &Ctx) -> Analysis {
    let stmts = statements(lines, form);
    let mut stack: Vec<Unit> = Vec::new();
    let mut done: Vec<Unit> = Vec::new();
    let mut types: TypeDefs = HashMap::new();
    let mut iface = 0usize;
    let mut ibody = 0usize;
    // name, parent type, components, past CONTAINS, components PRIVATE by default
    let mut in_type: Option<(String, Option<String>, Vec<(String, Decl)>, bool, bool)> = None;
    let mut next_id = 0;
    for (si, st) in stmts.iter().enumerate() {
        let ns = st.ns.as_str();
        if let Some(t) = in_type.as_mut() {
            if ns.starts_with("ENDTYPE") {
                let (n, ext, mut comps, _, dp) = in_type.take().unwrap();
                for c in &mut comps {
                    c.1.private = Some(c.1.private.unwrap_or(dp));
                }
                let module = stack.iter().rev().find(|u| matches!(u.kind, Kind::Module | Kind::Submod)).map(|u| u.name.clone());
                types.insert(n, TypeDef { ext, comps, module });
            } else if ns == "CONTAINS" {
                t.3 = true;
            } else if ns == "PRIVATE" && !t.3 {
                t.4 = true;
            } else if !t.3 {
                if let Some(ents) = parse_typedecl(ns) {
                    for e in ents {
                        if !e.decl.param {
                            t.2.push((e.name, e.decl));
                        }
                    }
                }
            }
            continue;
        }
        if iface > 0 {
            if ns.starts_with("ENDINTERFACE") {
                iface -= 1;
            } else if is_iface_start(ns) {
                iface += 1;
            } else if let Some(h) = parse_header(ns).filter(|h| matches!(h.kind, Kind::Sub | Kind::Func)) {
                // interface body: its name is a procedure (dummy procedure or external)
                if ibody == 0 {
                    if let Some(u) = stack.last_mut() {
                        u.decl(&h.name).external = true;
                    }
                }
                ibody += 1;
            } else if ibody > 0 && is_unit_end(ns) {
                ibody -= 1;
            }
            continue;
        }
        if let Some(h) = parse_header(ns) {
            let parent = stack.last();
            let mut u = Unit::new(next_id, parent.map(|p| p.id), h.kind, h.name, Some(si));
            // implicit rules are inherited from the host
            if let Some(p) = parent.filter(|p| p.implicit_seen) {
                u.implicit = p.implicit.clone();
            }
            next_id += 1;
            u.args = h.args;
            u.result = h.result;
            u.header_ty = h.ty;
            u.pure_ = h.pure_;
            u.sep = h.sep;
            stack.push(u);
            continue;
        }
        if is_unit_end(ns) {
            if let Some(mut u) = stack.pop() {
                u.end = Some(si);
                done.push(u);
            }
            continue;
        }
        if stack.is_empty() {
            stack.push(Unit::new(next_id, None, Kind::Program, "MAIN".into(), None));
            next_id += 1;
        }
        let u = stack.last_mut().unwrap();
        if ns == "CONTAINS" {
            u.contains = Some(si);
            u.in_spec = false;
            continue;
        }
        if u.contains.is_some() {
            continue;
        }
        if is_iface_start(ns) {
            iface += 1;
            continue;
        }
        if u.in_spec {
            if is_type_def(ns) {
                let (n, ext) = type_def_head(ns);
                in_type = Some((n, ext, vec![], false, false));
                continue;
            }
            match classify(ns, u) {
                Class::Spec => {
                    let is_use = ns.starts_with("USE") || ns.starts_with("IMPORT");
                    let imp = apply_spec(u, ns, ctx);
                    if imp {
                        u.implicit_seen = true;
                        u.anchor = Some(si);
                    } else if is_use && !u.implicit_seen {
                        u.anchor = Some(si);
                    }
                    continue;
                }
                Class::Neutral | Class::StmtFunc => continue,
                Class::Exec => {
                    u.in_spec = false;
                    u.first_exec = Some(si);
                }
            }
        }
        if ns.starts_with("FORMAT(") {
            continue;
        }
        scan_exec(u, si, ns);
    }
    Analysis { stmts, units: done, types }
}

// ---------- globals (modules, derived types) ----------

#[derive(Debug, Default)]
pub struct Globals {
    types: TypeDefs,
    /// module -> variables (type resolved)
    modules: HashMap<String, Vec<(String, Decl)>>,
    params: HashMap<String, i64>,
}

fn width_of(f: Form) -> usize {
    match f {
        Form::Fixed(w) => w,
        Form::Free => 72,
    }
}

/// Modules and derived types of all sources (`(path, preprocessed text)`).
pub fn scan_globals(srcs: &[(PathBuf, String)], incdirs: &[PathBuf], width: usize) -> Globals {
    let mut g = Globals::default();
    for (f, text) in srcs {
        let form = form_of(f, width);
        let ctx = Ctx { dir: f.parent().map(Path::to_path_buf).unwrap_or_default(), incdirs, form, depth: 0 };
        let a = analyze(&src_lines(text, form), form, &ctx);
        g.types.extend(a.types);
        for u in a.units {
            if u.kind != Kind::Module {
                continue;
            }
            g.params.extend(u.params.iter().map(|(k, v)| (k.clone(), *v)));
            g.modules.insert(u.name.clone(), module_vars(&u));
        }
    }
    g
}

fn module_vars(u: &Unit) -> Vec<(String, Decl)> {
    let mut vars = Vec::new();
    for (n, d) in &u.decls {
        if d.param || d.external {
            continue;
        }
        let mut d = d.clone();
        d.ty = u.ty_of(n);
        d.private = Some(u.access.get(n).copied().or(d.private).unwrap_or(u.default_private));
        if d.ty.is_some() {
            vars.push((n.clone(), d));
        }
    }
    vars.sort_by(|a, b| a.0.cmp(&b.0));
    vars
}

// ---------- instrumentation ----------

#[derive(Debug, Clone)]
struct TVar {
    label: String,
    expr: String,
    code: u8,
    array: bool,
    guards: Vec<String>,
    dims: Option<String>,
    /// local name the expression starts from
    root: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UnitInfo {
    pub name: String,
    pub file: String,
    /// label -> constant (lo, hi) bounds per dimension, if known
    pub dims: BTreeMap<String, Vec<(i64, i64)>>,
}

fn assumed_size(d: &str) -> bool {
    split_top(d, b',').last().map_or(false, |l| l.contains('*'))
}

fn eval_int(s: &str, params: &HashMap<String, i64>) -> Option<i64> {
    s.parse().ok().or_else(|| params.get(s).copied())
}

fn const_dims(d: &str, params: &HashMap<String, i64>) -> Option<Vec<(i64, i64)>> {
    split_top(d, b',')
        .into_iter()
        .map(|p| {
            let parts = split_top(p, b':');
            match parts.as_slice() {
                [hi] => Some((1, eval_int(hi, params)?)),
                [lo, hi] => Some((eval_int(lo, params)?, eval_int(hi, params)?)),
                _ => None,
            }
        })
        .collect()
}

fn slice(expr: &str, dims: &str, n: usize) -> String {
    let parts = split_top(dims, b',');
    let last = parts.last().copied().unwrap_or("*");
    let lo = match split_top(last, b':').as_slice() {
        [lo, _] => lo.to_string(),
        _ => "1".into(),
    };
    let mut v: Vec<String> = parts[..parts.len() - 1].iter().map(|_| ":".to_string()).collect();
    v.push(format!("{lo}:({lo})+{}", n.saturating_sub(1)));
    format!("{expr}({})", v.join(","))
}

pub struct Opts {
    pub assumed_size: usize,
    /// Append the runtime routine to this file.
    pub runtime: bool,
    /// Unit whose top-level loops get a trace record after them.
    pub probe: Option<String>,
    /// Open the trace with NEWUNIT (else: first free unit from 987654; LFortran)
    pub newunit: bool,
}

struct Ex<'a> {
    types: &'a TypeDefs,
    assumed: usize,
    /// module (or submodule ancestor) enclosing the traced unit
    scope: Option<String>,
}

impl Ex<'_> {
    /// Components accessible from `scope`.
    fn comps(&self, t: &str, depth: usize) -> Vec<(String, Decl)> {
        let Some(td) = self.types.get(t) else { return vec![] };
        let mut v = match &td.ext {
            Some(p) if depth < 4 => self.comps(p, depth + 1),
            _ => vec![],
        };
        let visible = td.module.is_none() || td.module == self.scope;
        v.extend(td.comps.iter().filter(|c| visible || c.1.private != Some(true)).cloned());
        v
    }

    #[allow(clippy::too_many_arguments)]
    fn expand(
        &self,
        label: String,
        expr: String,
        d: &Decl,
        ty: &Ty,
        guards: &[String],
        parent_array: Option<Option<String>>,
        depth: usize,
        out: &mut Vec<TVar>,
    ) {
        let mut g = guards.to_vec();
        if d.optional {
            g.push(format!("PRESENT({expr})"));
        }
        if d.alloc {
            g.push(format!("ALLOCATED({expr})"));
        } else if d.pointer {
            g.push(format!("ASSOCIATED({expr})"));
        }
        let mut e = expr;
        let mut dims = d.dims.clone();
        if let Some(dd) = &d.dims {
            if assumed_size(dd) {
                if self.assumed == 0 {
                    return;
                }
                e = slice(&e, dd, self.assumed);
                dims = None;
            }
        }
        let array = parent_array.is_some() || d.dims.is_some();
        let shown = match &parent_array {
            Some(pd) => pd.clone(),
            None => dims,
        };
        let push = |out: &mut Vec<TVar>, expr: String, code: u8| {
            out.push(TVar { label: label.clone(), expr, code, array, guards: g.clone(), dims: shown.clone(), root: String::new() })
        };
        match ty {
            Ty::Int => push(out, e, 2),
            Ty::Real => push(out, e, 1),
            Ty::Cplx => push(out, e, 3),
            Ty::Log => push(out, format!("MERGE(1,0,{e})"), 4),
            Ty::Derived(t) => {
                if depth >= 2 {
                    return;
                }
                for (cn, cd) in self.comps(t, 0) {
                    if array && (cd.dims.is_some() || cd.alloc || cd.pointer) {
                        continue;
                    }
                    let Some(cty) = cd.ty.clone() else { continue };
                    self.expand(
                        format!("{label}%{cn}"),
                        format!("{e}%{cn}"),
                        &cd,
                        &cty,
                        &g,
                        if array { Some(shown.clone()) } else { None },
                        depth + 1,
                        out,
                    );
                }
            }
            _ => {}
        }
    }
}

struct Cand {
    label: String,
    name: String,
    decl: Decl,
    ty: Ty,
    entry: bool,
}

fn candidates(u: &Unit, args: &[String], all: &HashMap<usize, &Unit>, g: &Globals, unit_names: &HashSet<String>) -> Vec<Cand> {
    let mut out: Vec<Cand> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |out: &mut Vec<Cand>, label: String, name: &str, d: Decl, ty: Option<Ty>, entry: bool| {
        let Some(ty) = ty else { return };
        if d.external || d.param || !seen.insert(name.to_string()) {
            return;
        }
        out.push(Cand { label, name: name.to_string(), decl: d, ty, entry });
    };
    for a in args {
        if a == "*" {
            continue;
        }
        let d = u.decls.get(a).cloned().unwrap_or_default();
        if d.dims.is_none() && u.func_like.contains(a) {
            continue;
        }
        // separate module procedure: undeclared dummies take the interface's type
        if u.sep && d.ty.is_none() {
            continue;
        }
        let entry = !d.intent_out;
        add(&mut out, a.clone(), a, d, u.ty_of(a), entry);
    }
    for (blk, n) in &u.commons {
        let d = u.decls.get(n).cloned().unwrap_or_default();
        add(&mut out, format!("/{blk}/{n}"), n, d, u.ty_of(n), true);
    }
    let usable = |n: &str| u.idents.contains(n) && !u.knows(n) && !unit_names.contains(n);
    // host association (internal procedure)
    let parent = u.parent.and_then(|p| all.get(&p)).copied();
    let mut modules: Vec<UseStmt> = u.uses.clone();
    if let Some(p) = parent {
        if matches!(p.kind, Kind::Module | Kind::Submod) {
            modules.push(UseStmt { module: p.name.clone(), only: false, map: vec![], host: true });
        } else {
            let mut names: Vec<&String> = p.decls.keys().chain(p.args.iter()).chain(p.commons.iter().map(|c| &c.1)).collect();
            names.sort();
            names.dedup();
            for n in names {
                if usable(n) && !(p.func_like.contains(n) && !p.has_dims(n)) && *n != p.name {
                    let d = p.decls.get(n).cloned().unwrap_or_default();
                    add(&mut out, format!("^{n}"), n, d, p.ty_of(n), true);
                }
            }
            modules.extend(p.uses.iter().cloned());
            if let Some(gp) = p.parent.and_then(|q| all.get(&q)) {
                if matches!(gp.kind, Kind::Module | Kind::Submod) {
                    modules.push(UseStmt { module: gp.name.clone(), only: false, map: vec![], host: true });
                }
            }
        }
    }
    for us in &modules {
        let Some(vars) = g.modules.get(&us.module) else { continue };
        let mut pairs: Vec<(String, String)> = us.map.clone();
        if !us.only {
            let renamed: HashSet<&String> = us.map.iter().map(|p| &p.1).collect();
            for (n, _) in vars {
                if !renamed.contains(n) {
                    pairs.push((n.clone(), n.clone()));
                }
            }
        }
        for (local, remote) in pairs {
            if !usable(&local) {
                continue;
            }
            if let Some((_, d)) = vars.iter().find(|(n, _)| *n == remote) {
                if d.private == Some(true) && !us.host {
                    continue;
                }
                add(&mut out, format!("{}::{remote}", us.module), &local, d.clone(), d.ty.clone(), true);
            }
        }
    }
    out
}

fn traced(u: &Unit, args: &[String], res: &str, all: &HashMap<usize, &Unit>, g: &Globals, ex: &Ex, unit_names: &HashSet<String>) -> (Vec<TVar>, Vec<TVar>) {
    let mut entry = Vec::new();
    let mut exit = Vec::new();
    for c in candidates(u, args, all, g, unit_names) {
        let mut v = Vec::new();
        ex.expand(c.label, c.name.clone(), &c.decl, &c.ty, &[], None, 0, &mut v);
        for t in &mut v {
            t.root = c.name.clone();
        }
        if c.entry {
            entry.extend(v.iter().cloned());
        }
        exit.extend(v);
    }
    if u.kind == Kind::Func {
        let r = res.to_string();
        let d = u.decls.get(&r).cloned().unwrap_or_default();
        let hty = if r == u.result.clone().unwrap_or_else(|| u.name.clone()) { u.header_ty.clone() } else { None };
        let ty = d.ty.clone().or(hty).or_else(|| if u.sep { None } else { u.ty_of(&r) });
        if let Some(ty) = ty {
            let k = exit.len();
            ex.expand(format!("={r}"), r.clone(), &d, &ty, &[], None, 0, &mut exit);
            for t in &mut exit[k..] {
                t.root = r.clone();
            }
        }
    }
    (entry, exit)
}

pub fn emit(form: Form, label: Option<&str>, text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    match form {
        Form::Fixed(_) => {
            let mut out = Vec::new();
            for (k, ch) in chars.chunks(66).enumerate() {
                let s: String = ch.iter().collect();
                if k == 0 {
                    out.push(format!("{:<5} {}", label.unwrap_or(""), s));
                } else {
                    out.push(format!("     &{s}"));
                }
            }
            out
        }
        Form::Free => {
            let lab = label.map(|l| format!("{l} ")).unwrap_or_default();
            let chunks: Vec<String> = chars.chunks(100).map(|c| c.iter().collect()).collect();
            let n = chunks.len();
            chunks
                .into_iter()
                .enumerate()
                .map(|(k, c)| {
                    let pre = if k == 0 { format!("      {lab}") } else { "     &".to_string() };
                    let post = if k + 1 < n { "&" } else { "" };
                    format!("{pre}{c}{post}")
                })
                .collect()
        }
    }
}

/// Expressions for SIZE and STORAGE_SIZE. A logical is traced as MERGE(1,0,x): its element
/// size is that of a default integer, and ifx rejects MERGE of an INTENT(OUT) dummy there.
fn sizes(t: &TVar) -> (&str, &str) {
    let e = t.expr.as_str();
    match e.strip_prefix("MERGE(1,0,").and_then(|r| r.strip_suffix(')')) {
        Some(x) if t.code == 4 => (x, "1"),
        _ => (e, e),
    }
}

fn trace_block(form: Form, unit: &str, tag: char, vars: &[TVar]) -> Vec<String> {
    let mut v = emit(form, None, &format!("CALL ZZRTB('{unit}','{tag}')"));
    if vars.is_empty() {
        return v;
    }
    v.extend(emit(form, None, "IF(ZZRTON.GT.0)THEN"));
    for t in vars {
        for g in &t.guards {
            v.extend(emit(form, None, &format!("IF({g})THEN")));
        }
        let e = &t.expr;
        let (base, ss) = sizes(t);
        let n = if t.array { format!("SIZE({base})") } else { "1".into() };
        // INTEGER*4 args: callers and runtime may differ in default integer size
        v.extend(emit(form, None, &format!("CALL ZZRTV('{}',{}_ZZRTK,INT({n},ZZRTK),INT(STORAGE_SIZE({ss})/8,ZZRTK))", t.label, t.code)));
        v.extend(emit(form, None, "IF(ZZRTON.EQ.2)THEN"));
        v.extend(emit(form, None, &format!("WRITE(ZZRTLU){e}")));
        v.extend(emit(form, None, "ELSE"));
        v.extend(digest(form, t));
        v.extend(emit(form, None, "ENDIF"));
        for _ in &t.guards {
            v.extend(emit(form, None, "ENDIF"));
        }
    }
    v.extend(emit(form, None, "ENDIF"));
    v
}

/// Digest call(s). Real/complex hash 4-byte words (K words per component, -0.0 folded to +0.0),
/// integer/logical hash bytes. Large named arrays are hashed slab by slab to bound the copy.
fn digest(form: Form, t: &TVar) -> Vec<String> {
    let e = &t.expr;
    let (base, ss) = sizes(t);
    let real = matches!(t.code, 1 | 3);
    let (rt, mold, unit) = if real { ("ZZRTD", "ZZRTW", 32) } else { ("ZZRTC", "ZZRTY", 8) };
    let k = match t.code {
        1 => format!(",INT(MAX(STORAGE_SIZE({e})/32,1),ZZRTK)"),
        3 => format!(",INT(MAX(STORAGE_SIZE({e})/64,1),ZZRTK)"),
        _ => String::new(),
    };
    // explicit SIZE: LFortran sizes an array-mold TRANSFER wrongly without it
    let call = |src: &str, cnt: &str, mode: u8| {
        let n = format!("INT({cnt}*(STORAGE_SIZE({ss})/{unit}),ZZRTK)");
        format!("CALL {rt}(TRANSFER({src},{mold},{n}),{n}{k},{mode}_ZZRTK)")
    };
    let rank = t.dims.as_deref().map(|d| split_top(d, b',').len()).unwrap_or(0);
    let named = t.array && (1..=9).contains(&rank) && e.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    if !named {
        // array constructor: contiguous copy (TRANSFER on strided sections is unreliable)
        let (src, n) = if t.array { (format!("(/{e}/)"), format!("SIZE({base})")) } else { (e.clone(), "1".into()) };
        return emit(form, None, &call(&src, &n, 3));
    }
    // nested blocks over every dimension; each chunk <= 65536 elements, copied via (/ /)
    // so strided assumed-shape actuals stay safe
    let mut v = emit(form, None, &format!("CALL {rt}({mold},0_ZZRTK{},1_ZZRTK)", if real { ",1_ZZRTK" } else { "" }));
    for d in 1..=rank {
        let step = if d == 1 {
            "65536".to_string()
        } else {
            let prod: Vec<String> = (1..d).map(|k| format!("DBLE(SIZE({e},{k}))")).collect();
            format!("MAX(1,INT(65536D0/MAX(1D0,{})))", prod.join("*"))
        };
        v.extend(emit(form, None, &format!("ZZRS{d}={step}")));
    }
    for d in (1..=rank).rev() {
        v.extend(emit(form, None, &format!("DO ZZRT{d}=LBOUND({e},{d}),UBOUND({e},{d}),ZZRS{d}")));
    }
    let idx: Vec<String> = (1..=rank).map(|d| format!("ZZRT{d}:MIN(ZZRT{d}+ZZRS{d}-1,UBOUND({e},{d}))")).collect();
    let sec = format!("{e}({})", idx.join(","));
    v.extend(emit(form, None, &call(&format!("(/{sec}/)"), &format!("SIZE({sec})"), 0)));
    for _ in 0..rank {
        v.extend(emit(form, None, "ENDDO"));
    }
    v.extend(emit(form, None, &format!("CALL {rt}({mold},0_ZZRTK{},2_ZZRTK)", if real { ",1_ZZRTK" } else { "" })));
    v
}

fn rt_decls(form: Form, entries: bool) -> Vec<String> {
    let mut v = emit(form, None, "INTEGER*4 ZZRTON,ZZRTLU,ZZRTW(1)");
    v.extend(emit(form, None, "INTEGER*1 ZZRTY(1)"));
    v.extend(emit(form, None, "COMMON /ZZRT/ ZZRTON,ZZRTLU,ZZRTW,ZZRTY"));
    v.push("!$OMP THREADPRIVATE(/ZZRT/)".into());
    v.extend(emit(form, None, "EXTERNAL ZZRTB,ZZRTV,ZZRTD,ZZRTC"));
    v.extend(emit(form, None, "INTEGER ZZRTK"));
    v.extend(emit(form, None, "INTEGER ZZRT1,ZZRT2,ZZRT3,ZZRT4,ZZRT5,ZZRT6,ZZRT7,ZZRT8,ZZRT9"));
    v.extend(emit(form, None, "INTEGER ZZRS1,ZZRS2,ZZRS3,ZZRS4,ZZRS5,ZZRS6,ZZRS7,ZZRS8,ZZRS9"));
    v.extend(emit(form, None, "PARAMETER (ZZRTK=KIND(ZZRTON))"));
    if entries {
        v.extend(emit(form, None, "INTEGER ZZRTEN"));
    }
    v
}

fn strip_label(form: Form, line: &str) -> String {
    match form {
        Form::Fixed(_) => {
            let c: Vec<char> = line.chars().collect();
            if c.len() <= 5 {
                return String::new();
            }
            format!("     {}", c[5..].iter().collect::<String>())
        }
        Form::Free => {
            let t = line.trim_start();
            let d = t.chars().take_while(|c| c.is_ascii_digit()).count();
            format!("      {}", t[d..].trim_start())
        }
    }
}

fn is_directive(line: &str) -> bool {
    let t = line.trim_start();
    let b = t.as_bytes();
    b.len() >= 2 && matches!(b[0], b'!' | b'c' | b'C' | b'*') && b[1] == b'$'
}

/// Line before which code for statement `si` is inserted: above any opening
/// directives (e.g. `!$omp parallel do`) that belong to the statement.
fn insert_pos(lines: &[String], stmts: &[Stmt], si: usize) -> usize {
    let first = stmts[si].first;
    let floor = if si > 0 { stmts[si - 1].last + 1 } else { 0 };
    let mut p = first;
    let mut k = first;
    while k > floor {
        k -= 1;
        let t = lines[k].trim_start();
        if is_directive(t) {
            let ns: String = t.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_uppercase();
            if ns[2..].contains("END") && (ns[2..].starts_with("OMPEND") || ns[2..].starts_with("ACCEND")) {
                break;
            }
            p = k;
        } else if !(t.is_empty() || t.starts_with('!') || (form_comment(&lines[k]))) {
            break;
        }
    }
    p
}

/// Condition of a one-line free-form `IF (cond) RETURN`, as written (blanks kept).
fn raw_if_cond(form: Form, lines: &[String], st: &Stmt) -> Option<String> {
    if form != Form::Free || st.first != st.last {
        return None;
    }
    let l = &lines[st.first];
    let t = l[..comment_pos(l, None)].trim_start();
    let t = t.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start();
    if !t.get(..2)?.eq_ignore_ascii_case("IF") {
        return None;
    }
    let r = t[2..].trim_start();
    if !r.starts_with('(') {
        return None;
    }
    let c = match_paren(r, 0);
    Some(r[1..c].trim().to_string())
}

fn form_comment(l: &str) -> bool {
    matches!(l.chars().next(), Some('C' | 'c' | '*'))
}

fn directive_words(line: &str) -> Vec<String> {
    let t = line.trim_start();
    t.get(2..).unwrap_or("").split_whitespace().map(|w| w.to_ascii_lowercase()).collect()
}

/// Label of a DO statement (`Some("")` for block DO), or None if not a DO.
fn do_label(ns: &str) -> Option<String> {
    let id = ident(ns);
    let ns = match ns[id.len()..].strip_prefix(':') {
        Some(r) if !id.is_empty() && !r.starts_with(':') => r,
        _ => ns,
    };
    let r = ns.strip_prefix("DO")?;
    if r.is_empty() || r.starts_with("WHILE(") || r.starts_with("CONCURRENT(") {
        return Some(String::new());
    }
    let d = r.bytes().take_while(|c| c.is_ascii_digit()).count();
    let body = r[d..].strip_prefix(',').unwrap_or(&r[d..]);
    let lhs = body.split('=').next().unwrap_or("");
    let is_loop = body.starts_with("WHILE(")
        || (has_top_eq(body) && split_top(body, b',').len() >= 2 && !lhs.is_empty() && lhs.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'));
    is_loop.then(|| norm_label(&r[..d]))
}

fn norm_label(l: &str) -> String {
    let t = l.trim_start_matches('0');
    if t.is_empty() && !l.is_empty() { "0".into() } else { t.into() }
}

/// Top-level loops (DO statement, terminating statement) between statements `from` and `to`,
/// outside BLOCK/ASSOCIATE/SELECT constructs and OpenMP parallel regions. None with OpenACC.
fn loop_spans(lines: &[String], stmts: &[Stmt], from: usize, to: usize) -> Vec<(usize, usize)> {
    // directives before the first statement (`!$omp parallel` right after the declarations)
    let lo = match from {
        0 => 0,
        f => stmts.get(f - 1).map_or(0, |s| s.last + 1),
    };
    let hi = stmts.get(to).map_or(lines.len(), |s| s.first);
    if lines[lo..hi].iter().any(|l| is_directive(l) && l.trim_start()[2..].to_ascii_lowercase().starts_with("acc")) {
        return vec![];
    }
    let mut out = Vec::new();
    // (start stmt, label or "", probe-able)
    let mut open: Vec<(usize, String, bool)> = Vec::new();
    let (mut cons, mut par) = (0usize, 0usize);
    let mut line = lo;
    for si in from..to.min(stmts.len()) {
        let st = &stmts[si];
        while line < st.first {
            if is_directive(&lines[line]) {
                let w = directive_words(&lines[line]);
                let (w0, w1, w2) = (w.first().map_or("", |x| x.as_str()), w.get(1).map_or("", |x| x.as_str()), w.get(2).map_or("", |x| x.as_str()));
                let combined = matches!(w2, "do" | "sections" | "workshare" | "loop");
                if w0 == "omp" && w1 == "parallel" && !combined {
                    par += 1;
                } else if w0 == "omp" && w1 == "end" && w2 == "parallel" && !matches!(w.get(3).map(|x| x.as_str()), Some("do" | "sections" | "workshare" | "loop")) {
                    par = par.saturating_sub(1);
                }
            }
            line += 1;
        }
        line = st.last + 1;
        let ns = &st.ns;
        let id = ident(ns);
        let body = match ns[id.len()..].strip_prefix(':') {
            Some(r) if !id.is_empty() && !r.starts_with(':') => r,
            _ => ns.as_str(),
        };
        if body == "BLOCK" || ["ASSOCIATE(", "SELECTTYPE(", "SELECTRANK(", "SELECTCASE("].iter().any(|k| body.starts_with(k)) {
            cons += 1;
        } else if (ns.starts_with("ENDBLOCK") && !ns.starts_with("ENDBLOCKDATA")) || ns.starts_with("ENDASSOCIATE") || ns.starts_with("ENDSELECT") {
            cons = cons.saturating_sub(1);
        }
        let mut closed = None;
        if let Some(l) = do_label(ns) {
            open.push((si, l, cons == 0 && par == 0));
        } else if ns.starts_with("ENDDO") {
            if open.last().is_some_and(|o| o.1.is_empty()) {
                closed = open.pop();
            }
        }
        if let Some(l) = st.label.as_deref().map(norm_label) {
            while open.last().is_some_and(|o| o.1 == l) {
                closed = open.pop();
            }
        }
        if let Some((s0, _, ok)) = closed {
            if open.is_empty() && ok {
                out.push((s0, si));
            }
        }
    }
    out
}

/// Local variables assigned in statements `a..=b` (left-hand side roots).
fn assigned(u: &Unit, stmts: &[Stmt], a: usize, b: usize) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for st in &stmts[a..=b] {
        let mut ns = st.ns.as_str();
        if ns.starts_with("IF(") {
            let c = match_paren(ns, 2);
            ns = &ns[(c + 1).min(ns.len())..];
        }
        if do_label(ns).is_some() || !has_top_eq(ns) {
            continue;
        }
        let id = ident(ns);
        if id.is_empty() || v.iter().any(|x| x == id) {
            continue;
        }
        let rest = &ns[id.len()..];
        if !(rest.starts_with('=') || rest.starts_with('(') || rest.starts_with('%')) {
            continue;
        }
        if rest.starts_with('(') && !u.has_dims(id) && !matches!(u.ty_of(id), Some(Ty::Derived(_))) {
            continue;
        }
        v.push(id.to_string());
    }
    v
}

/// Dummies whose first mention is a plain assignment of the whole variable, before any
/// construct or jump: the entry value is never read (F77 stand-in for INTENT(OUT)).
fn set_before_use(args: &[String], stmts: &[Stmt], from: usize, to: usize) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut left: Vec<&String> = args.iter().filter(|a| *a != "*").collect();
    for st in &stmts[from.min(stmts.len())..to.min(stmts.len())] {
        if left.is_empty() {
            break;
        }
        let ns = st.ns.as_str();
        let id = ident(ns);
        let rhs = ns[id.len()..]
            .strip_prefix('=')
            .filter(|r| !id.is_empty() && !r.starts_with(['=', '>']) && split_top(r, b',').len() == 1);
        if let Some(r) = rhs {
            if let Some(k) = left.iter().position(|a| a.as_str() == id) {
                if !mentions(r, id) {
                    out.insert(id.to_string());
                }
                left.remove(k);
            }
            left.retain(|a| !mentions(r, a));
            continue;
        }
        let after_if = ns.strip_prefix("IF(").map(|_| &ns[(match_paren(ns, 2) + 1).min(ns.len())..]);
        let jumps = ["GOTO", "RETURN", "EXIT", "CYCLE", "ERR=", "END=", "EOR=", "ENTRY"].iter().any(|k| ns.contains(k))
            || ns.ends_with("THEN")
            || ["DO", "SELECT", "BLOCK", "ASSOCIATE", "WHERE(", "FORALL(", "CRITICAL", "CHANGETEAM"].iter().any(|k| ns.starts_with(k))
            || after_if.is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
            || (ns.starts_with("CALL") && ns.contains('*'));
        if jumps {
            break;
        }
        left.retain(|a| !mentions(ns, a));
    }
    out
}

/// `name` appears as a token of a normalized statement (outside strings, not a number part).
fn mentions(ns: &str, name: &str) -> bool {
    let b = ns.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'\'' || c == b'"' {
            i += 1;
            while i < b.len() && b[i] != c {
                i += 1;
            }
            i += 1;
        } else if c.is_ascii_alphanumeric() || c == b'_' {
            let j = i + b[i..].iter().take_while(|x| x.is_ascii_alphanumeric() || **x == b'_' || **x == b'$').count();
            if c.is_ascii_alphabetic() && &ns[i..j] == name {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

pub struct Instrumented {
    pub text: String,
    pub units: Vec<UnitInfo>,
    /// loop probes inserted (`Opts::probe`)
    pub probes: usize,
}

/// Instrument all non-pure subroutines/functions whose name passes `filter`.
#[allow(clippy::too_many_arguments)]
pub fn instrument(
    text: &str,
    form: Form,
    rel: &str,
    dir: &Path,
    incdirs: &[PathBuf],
    globals: &Globals,
    filter: &dyn Fn(&str) -> bool,
    opts: &Opts,
) -> Result<Instrumented> {
    let lines = src_lines(text, form);
    let ctx = Ctx { dir: dir.to_path_buf(), incdirs, form, depth: 0 };
    let a = analyze(&lines, form, &ctx);
    let stmts = &a.stmts;
    let mut types = globals.types.clone();
    types.extend(a.types.clone());
    let mut local = Globals { types: HashMap::new(), modules: globals.modules.clone(), params: globals.params.clone() };
    for u in a.units.iter().filter(|u| u.kind == Kind::Module) {
        local.modules.insert(u.name.clone(), module_vars(u));
        local.params.extend(u.params.iter().map(|(k, v)| (k.clone(), *v)));
    }
    let globals = &local;
    let all: HashMap<usize, &Unit> = a.units.iter().map(|u| (u.id, u)).collect();
    let unit_names: HashSet<String> = a.units.iter().map(|u| u.name.clone()).collect();
    let mut used_labels: HashSet<u32> = stmts.iter().filter_map(|s| s.label.as_deref()?.parse().ok()).collect();
    let mut new_label = || {
        let mut l = 99999u32;
        while used_labels.contains(&l) {
            l -= 1;
        }
        used_labels.insert(l);
        l.to_string()
    };

    let mut before: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut after: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut replace: BTreeMap<usize, (usize, Vec<String>)> = BTreeMap::new();
    let mut infos = Vec::new();
    let mut nprobes = 0;

    for u in &a.units {
        if !matches!(u.kind, Kind::Sub | Kind::Func) || u.pure_ || u.header.is_none() || !filter(&u.name) {
            continue;
        }
        let (Some(anchor), Some(end)) = (u.anchor, u.end) else { continue };
        let res = u.result.clone().unwrap_or_else(|| u.name.clone());
        let mut scope = None;
        let mut p = u.parent;
        while let Some(q) = p.and_then(|id| all.get(&id)) {
            if matches!(q.kind, Kind::Module | Kind::Submod) {
                scope = Some(q.name.clone());
                break;
            }
            p = q.parent;
        }
        let ex = Ex { types: &types, assumed: opts.assumed_size, scope };
        let (mut ev, xv) = traced(u, &u.args, &res, &all, globals, &ex, &unit_names);
        let exit_at = u.contains.unwrap_or(end);
        let entry_at = u.first_exec.unwrap_or(exit_at);
        // internal procedures may read dummies by host association: keep them all
        let outs = if u.contains.is_none() { set_before_use(&u.args, stmts, entry_at, exit_at) } else { HashSet::new() };
        ev.retain(|t| !outs.contains(&t.root));
        let multi = !u.entries.is_empty();
        let entry_tv: Vec<(Vec<TVar>, Vec<TVar>)> =
            u.entries.iter().map(|(_, ename, eargs)| traced(u, eargs, ename, &all, globals, &ex, &unit_names)).collect();
        let exvs: Vec<Vec<TVar>> = entry_tv.iter().map(|x| x.1.clone()).collect();

        // loop probes for the requested name (0: the unit, k: its k-th ENTRY): a checkpoint
        // right after entry ("@0") and after each top-level loop, all with the same variables
        let pidx = opts.probe.as_deref().and_then(|p| {
            if p == u.name {
                Some(0)
            } else {
                u.entries.iter().position(|e| e.1 == p).map(|k| k + 1)
            }
        });
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut pv: Vec<TVar> = Vec::new();
        if let Some(k) = pidx {
            spans = loop_spans(&lines, stmts, entry_at, exit_at)
                .into_iter()
                .filter(|(_, b0)| {
                    !replace.contains_key(&stmts[*b0].first) && !u.returns.iter().any(|r| r.0 == *b0) && !u.entries.iter().any(|e| e.0 == *b0)
                })
                .collect();
            if !spans.is_empty() {
                pv = if k == 0 { xv.clone() } else { exvs[k - 1].clone() };
                let dummies: HashSet<&String> = u.args.iter().chain(u.entries.iter().flat_map(|e| e.2.iter())).collect();
                // implicitly typed names count as locals only in a standalone F77-style unit
                let implicit_ok = u.parent.is_none() && u.uses.is_empty();
                let mut names: Vec<String> = Vec::new();
                for (a0, b0) in &spans {
                    for n in assigned(u, stmts, *a0, *b0) {
                        if !names.contains(&n) {
                            names.push(n);
                        }
                    }
                }
                for n in names {
                    if pv.iter().any(|t| t.root == n) || dummies.contains(&n) || u.commons.iter().any(|c| c.1 == n) {
                        continue;
                    }
                    let d = u.decls.get(&n).cloned().unwrap_or_default();
                    if d.param || d.external || d.pointer || (d.ty.is_none() && d.dims.is_none() && !implicit_ok) {
                        continue;
                    }
                    let Some(ty) = d.ty.clone().or_else(|| u.ty_of(&n)) else { continue };
                    let k0 = pv.len();
                    ex.expand(format!("~{n}"), n.clone(), &d, &ty, &[], None, 0, &mut pv);
                    for t in &mut pv[k0..] {
                        t.root = n.clone();
                    }
                }
            }
        }
        let pname = opts.probe.clone().unwrap_or_default();
        let probe_block = |line: usize| -> Vec<String> {
            let mut v = Vec::new();
            if multi {
                v.extend(emit(form, None, &format!("IF(ZZRTEN.EQ.{})THEN", pidx.unwrap_or(0))));
            }
            v.extend(trace_block(form, &format!("{pname}@{line}"), 'L', &pv));
            if multi {
                v.extend(emit(form, None, "ENDIF"));
            }
            v
        };
        nprobes += spans.len();

        let mut params = globals.params.clone();
        params.extend(u.params.iter().map(|(k, v)| (k.clone(), *v)));
        let info = |name: &str, vars: &[&[TVar]]| {
            let mut dims = BTreeMap::new();
            for v in vars.iter().flat_map(|x| x.iter()) {
                if let Some(d) = v.dims.as_deref().and_then(|d| const_dims(d, &params)) {
                    dims.insert(v.label.clone(), d);
                }
            }
            UnitInfo { name: name.to_string(), file: rel.to_string(), dims }
        };
        let none: &[TVar] = &[];
        infos.push(info(&u.name, &[&ev, &xv, if pidx == Some(0) { &pv } else { none }]));
        for (a0, b0) in &spans {
            // after the loop and any closing directives (!$omp end parallel do)
            let mut p = stmts[*b0].last;
            let mut k = p + 1;
            while k < lines.len() {
                let t = lines[k].trim();
                if t.is_empty() {
                    k += 1;
                } else if is_directive(&lines[k]) && directive_words(&lines[k]).get(1).is_some_and(|w| w == "end") {
                    p = k;
                    k += 1;
                } else {
                    break;
                }
            }
            after.entry(p).or_default().extend(probe_block(stmts[*a0].first + 1));
        }

        after.entry(stmts[anchor].last).or_default().extend(rt_decls(form, multi));
        // ZZRTEN is written only by the tracing thread: safe if locals are static (-fno-automatic, -save)
        let set_en = |k: usize| emit(form, None, &format!("IF(ZZRTLU.NE.0)ZZRTEN={k}"));
        let mut eb = trace_block(form, &u.name, 'E', &ev);
        if multi {
            eb.extend(set_en(0));
        }
        if pidx == Some(0) && !spans.is_empty() {
            eb.extend(probe_block(0));
        }
        before.entry(insert_pos(&lines, stmts, entry_at)).or_default().extend(eb);

        for (k, (si, ename, _)) in u.entries.iter().enumerate() {
            let st = &stmts[*si];
            let (eev, exv) = &entry_tv[k];
            infos.push(info(ename, &[eev, exv, if pidx == Some(k + 1) { &pv } else { none }]));
            let l = new_label();
            let mut out = emit(form, None, &format!("GOTO {l}"));
            out.extend(lines[st.first..=st.last].iter().cloned());
            out.extend(trace_block(form, ename, 'E', eev));
            out.extend(set_en(k + 1));
            if pidx == Some(k + 1) && !spans.is_empty() {
                out.extend(probe_block(0));
            }
            out.extend(emit(form, Some(&l), "CONTINUE"));
            replace.insert(st.first, (st.last, out));
        }
        // exit block follows the entry point actually used; names shadowed by
        // an enclosing BLOCK / ASSOCIATE are left out
        let exit_block = |shadow: &[String]| -> Vec<String> {
            let keep = |v: &[TVar]| -> Vec<TVar> { v.iter().filter(|t| !shadow.contains(&t.root)).cloned().collect() };
            let mut xb = if multi { emit(form, None, "IF(ZZRTEN.EQ.0)THEN") } else { vec![] };
            xb.extend(trace_block(form, &u.name, 'X', &keep(&xv)));
            for (k, (_, ename, _)) in u.entries.iter().enumerate() {
                xb.extend(emit(form, None, &format!("ELSE IF(ZZRTEN.EQ.{})THEN", k + 1)));
                xb.extend(trace_block(form, ename, 'X', &keep(&exvs[k])));
            }
            if multi {
                xb.extend(emit(form, None, "ENDIF"));
            }
            xb
        };
        let xb = exit_block(&[]);

        for (si, r, shadow) in &u.returns {
            let st = &stmts[*si];
            let lab = st.label.as_deref();
            let xr = if shadow.is_empty() { xb.clone() } else { exit_block(shadow) };
            let mut out = Vec::new();
            match r {
                Ret::Plain(alt) => {
                    if lab.is_some() {
                        out.extend(emit(form, lab, "CONTINUE"));
                    }
                    out.extend(xr);
                    out.extend(emit(form, None, &format!("RETURN {alt}")));
                }
                Ret::If { cond, alt } => {
                    let cond = raw_if_cond(form, &lines, st).unwrap_or_else(|| cond.clone());
                    out.extend(emit(form, lab, &format!("IF({cond})THEN")));
                    out.extend(xr);
                    out.extend(emit(form, None, &format!("RETURN {alt}")));
                    out.extend(emit(form, None, "ENDIF"));
                }
            }
            replace.insert(st.first, (st.last, out));
        }

        let st = &stmts[exit_at];
        // skip unreachable exit block after a final unlabeled RETURN
        let prev_return = exit_at > 0
            && u.contains.is_none()
            && u.returns.iter().any(|(si, r, _)| *si + 1 == exit_at && matches!(r, Ret::Plain(_)) && stmts[*si].label.is_none());
        if u.contains.is_none() && st.label.is_some() {
            let mut out = emit(form, st.label.as_deref(), "CONTINUE");
            out.extend(xb);
            out.push(strip_label(form, &lines[st.first]));
            out.extend(lines[st.first + 1..=st.last].iter().cloned());
            replace.insert(st.first, (st.last, out));
        } else if !prev_return {
            before.entry(insert_pos(&lines, stmts, exit_at)).or_default().extend(xb);
        }
    }

    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        if let Some(v) = before.get(&i) {
            for l in v {
                out.push_str(l);
                out.push('\n');
            }
        }
        if let Some((last, rep)) = replace.get(&i) {
            for l in rep {
                out.push_str(l);
                out.push('\n');
            }
            i = last + 1;
            continue;
        }
        out.push_str(&lines[i]);
        out.push('\n');
        if let Some(v) = after.get(&i) {
            for l in v {
                out.push_str(l);
                out.push('\n');
            }
        }
        i += 1;
    }
    if opts.runtime {
        out.push_str(&runtime(opts.newunit));
    }
    Ok(Instrumented { text: out, units: infos, probes: nprobes })
}

/// Trace runtime, optionally without NEWUNIT.
pub fn runtime(newunit: bool) -> String {
    if newunit {
        return RUNTIME.to_string();
    }
    RUNTIME
        .replacen("      INTEGER MODE, LU, L, ST, I\n", "      INTEGER MODE, LU, L, ST, I\n      LOGICAL OP\n", 1)
        .replacen(
            "         OPEN(NEWUNIT=LU,",
            "         LU = 987654\n   12    INQUIRE (UNIT=LU, OPENED=OP)\n         IF (OP) THEN\n            LU = LU + 1\n            GOTO 12\n         ENDIF\n         OPEN(UNIT=LU,",
            1,
        )
}

/// Trace runtime. Valid as both fixed and free form, F77 names, no modules.
/// Binary stream: event = -1, mode, tag, len, name; var = len, label, code, n, esz, (data | i64 digest).
pub const RUNTIME: &str = "\
!     zure trace runtime
      SUBROUTINE ZZRTB(NAME, TAG)
      IMPLICIT NONE
      CHARACTER*(*) NAME, TAG
      INTEGER*4 ZZRTON, ZZRTLU, ZZRTW(1)
      INTEGER*1 ZZRTY(1)
      COMMON /ZZRT/ ZZRTON, ZZRTLU, ZZRTW, ZZRTY
!$OMP THREADPRIVATE(/ZZRT/)
!$    INTEGER*4 OMP_GET_THREAD_NUM
!$    EXTERNAL OMP_GET_THREAD_NUM
      INTEGER*8 N, FROM, LIM, DLIM
      INTEGER*4 M4, T4, L4
      INTEGER MODE, LU, L, ST, I
      CHARACTER*1024 PATH, BUF
      CHARACTER*20 EV(5)
      CHARACTER*7 SR, AW, AC
      SAVE N, FROM, LIM, DLIM, MODE, LU
      DATA N /0/, FROM /1/, LIM /0/, DLIM /0/, MODE /-1/, LU /0/
      DATA SR /'REPLACE'/, AW /'WRITE'/, AC /'STREAM'/
      DATA EV(1) /'OMPI_COMM_WORLD_RANK'/
      DATA EV(2) /'PMI_RANK'/
      DATA EV(3) /'PMIX_RANK'/
      DATA EV(4) /'MV2_COMM_WORLD_RANK'/
      DATA EV(5) /'SLURM_PROCID'/
      ZZRTON = 0
!$    IF (OMP_GET_THREAD_NUM() .NE. 0) RETURN
      IF (MODE .EQ. -1) THEN
         MODE = 0
         CALL GET_ENVIRONMENT_VARIABLE('ZURE_TRACE', PATH, L, ST)
         IF (ST .NE. 0 .OR. L .EQ. 0) RETURN
         DO 10 I = 1, 5
            CALL GET_ENVIRONMENT_VARIABLE(TRIM(EV(I)), BUF, L, ST)
            IF (ST .EQ. 0 .AND. L .GT. 0) THEN
               PATH = TRIM(PATH)//'.'//BUF(1:L)
               GOTO 11
            ENDIF
   10    CONTINUE
   11    CONTINUE
         CALL GET_ENVIRONMENT_VARIABLE('ZURE_TRACE_FROM', BUF, L, ST)
         IF (ST .EQ. 0 .AND. L .GT. 0) READ (BUF(1:L), *) FROM
         CALL GET_ENVIRONMENT_VARIABLE('ZURE_TRACE_LIMIT', BUF, L, ST)
         IF (ST .EQ. 0 .AND. L .GT. 0) READ (BUF(1:L), *) LIM
         CALL GET_ENVIRONMENT_VARIABLE('ZURE_TRACE_DLIMIT', BUF, L, ST)
         IF (ST .EQ. 0 .AND. L .GT. 0) READ (BUF(1:L), *) DLIM
         OPEN(NEWUNIT=LU,FILE=TRIM(PATH),ACCESS=AC,STATUS=SR,ACTION=AW)
         MODE = 1
      ENDIF
      IF (MODE .EQ. 0) RETURN
      N = N + 1
      IF (N .GE. FROM .AND. N - FROM .LT. LIM) THEN
         ZZRTON = 2
      ELSE IF (N .LT. FROM .AND. DLIM .LT. 0) THEN
         ZZRTON = 0
      ELSE IF (N .LT. FROM .AND. (DLIM .EQ. 0 .OR. N .LE. DLIM)) THEN
         ZZRTON = 1
      ELSE
         M4 = -3
         WRITE (LU) M4
         CLOSE (LU)
         MODE = 0
         RETURN
      ENDIF
      ZZRTLU = LU
      M4 = -1
      T4 = ICHAR(TAG(1:1))
      L4 = LEN(NAME)
      WRITE (LU) M4, ZZRTON, T4, L4, NAME
      END

      SUBROUTINE ZZRTV(LABEL, CODE, N, ESZ)
      IMPLICIT NONE
      CHARACTER*(*) LABEL
      INTEGER*4 CODE, N, ESZ
      INTEGER*4 ZZRTON, ZZRTLU, ZZRTW(1)
      INTEGER*1 ZZRTY(1)
      COMMON /ZZRT/ ZZRTON, ZZRTLU, ZZRTW, ZZRTY
!$OMP THREADPRIVATE(/ZZRT/)
      INTEGER*4 L4
      L4 = LEN(LABEL)
      WRITE (ZZRTLU) L4, LABEL, CODE, N, ESZ
      END

      SUBROUTINE ZZRTD(W, N, K, M)
!     M: 1 reset, 2 write, 3 both
      IMPLICIT NONE
      INTEGER*4 N, K, M
      INTEGER*4 W(*)
      INTEGER*4 ZZRTON, ZZRTLU, ZZRTW(1)
      INTEGER*1 ZZRTY(1)
      COMMON /ZZRT/ ZZRTON, ZZRTLU, ZZRTW, ZZRTY
!$OMP THREADPRIVATE(/ZZRT/)
      INTEGER*8 H1, H2, X
      INTEGER*4 MN, ONE
      INTEGER*1 E1(4)
      INTEGER I, J, Z, KK, HI
      SAVE H1, H2
      IF (M .EQ. 1 .OR. M .EQ. 3) THEN
         H1 = 1
         H2 = 1
      ENDIF
      MN = -2147483647 - 1
      KK = MAX(K, 1)
!     sign word: last of the group on little-endian, first on big-endian
      ONE = 1
      E1 = TRANSFER(ONE, E1)
      HI = KK - 1
      IF (E1(1) .NE. 1) HI = 0
      DO 20 I = 1, N - KK + 1, KK
         Z = 0
         DO 10 J = I, I + KK - 1
            IF (W(J) .NE. 0) Z = Z + 1
   10    CONTINUE
!        -0.0: only the sign bit set
         IF (Z .EQ. 1 .AND. W(I+HI) .EQ. MN) Z = 0
         DO 15 J = I, I + KK - 1
            X = W(J)
            IF (Z .EQ. 0) X = 0
            X = X + 2147483647 + 1
            H1 = MOD(H1 * 1000003 + X, 2147483647)
            H2 = MOD(H2 * 999983 + X, 2147483629)
   15    CONTINUE
   20 CONTINUE
      IF (M .GE. 2) THEN
         X = H1 * 65536 * 65536 + H2
         WRITE (ZZRTLU) X
      ENDIF
      END

      SUBROUTINE ZZRTC(B, N, M)
      IMPLICIT NONE
      INTEGER*4 N, M
      INTEGER*1 B(*)
      INTEGER*4 ZZRTON, ZZRTLU, ZZRTW(1)
      INTEGER*1 ZZRTY(1)
      COMMON /ZZRT/ ZZRTON, ZZRTLU, ZZRTW, ZZRTY
!$OMP THREADPRIVATE(/ZZRT/)
      INTEGER*8 H1, H2, X
      INTEGER I
      SAVE H1, H2
      IF (M .EQ. 1 .OR. M .EQ. 3) THEN
         H1 = 1
         H2 = 1
      ENDIF
      DO 10 I = 1, N
         X = B(I)
         X = X + 128
         H1 = MOD(H1 * 1000003 + X, 2147483647)
         H2 = MOD(H2 * 999983 + X, 2147483629)
   10 CONTINUE
      IF (M .GE. 2) THEN
         X = H1 * 65536 * 65536 + H2
         WRITE (ZZRTLU) X
      ENDIF
      END
";

/// Order sources so that modules are compiled before their users.
/// `texts[i]` holds the preprocessed variants of `files[i]` (one per flag set); their
/// dependencies are merged. Returns the ordered files and, per file, indices of files it depends on.
pub fn module_order(files: &[PathBuf], texts: &[Vec<String>], width: usize) -> (Vec<PathBuf>, Vec<Vec<usize>>) {
    let mut defs: HashMap<String, usize> = HashMap::new();
    let mut uses: Vec<Vec<String>> = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let mut u = Vec::new();
        let form = form_of(f, width);
        for text in &texts[i] {
            for st in statements(&src_lines(text, form), form) {
                let ns = st.ns.as_str();
                if let Some(r) = ns.strip_prefix("MODULE") {
                    if !r.starts_with("PROCEDURE") && !r.starts_with("SUBROUTINE") && !r.starts_with("FUNCTION") && !has_top_eq(ns) {
                        defs.insert(ident(r).to_string(), i);
                    }
                } else if let Some(r) = ns.strip_prefix("SUBMODULE(") {
                    u.push(ident(r).to_string());
                } else if let Some(us) = parse_use(ns) {
                    u.push(us.module);
                }
            }
        }
        u.sort();
        u.dedup();
        uses.push(u);
    }
    let mut order = Vec::new();
    let mut state = vec![0u8; files.len()];
    fn visit(i: usize, uses: &[Vec<String>], defs: &HashMap<String, usize>, st: &mut [u8], o: &mut Vec<usize>) {
        if st[i] != 0 {
            return;
        }
        st[i] = 1;
        for m in &uses[i] {
            if let Some(&j) = defs.get(m) {
                if j != i {
                    visit(j, uses, defs, st, o);
                }
            }
        }
        st[i] = 2;
        o.push(i);
    }
    for i in 0..files.len() {
        visit(i, &uses, &defs, &mut state, &mut order);
    }
    let pos: HashMap<usize, usize> = order.iter().enumerate().map(|(p, &i)| (i, p)).collect();
    let deps = order
        .iter()
        .map(|&i| {
            let mut d: Vec<usize> = uses[i].iter().filter_map(|m| defs.get(m)).filter(|&&j| j != i).map(|j| pos[j]).collect();
            d.sort();
            d.dedup();
            d
        })
        .collect();
    (order.into_iter().map(|i| files[i].clone()).collect(), deps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str, form: Form) -> (String, Vec<UnitInfo>) {
        let g = Globals::default();
        let o = Opts { assumed_size: 1, runtime: false, probe: None, newunit: true };
        let r = instrument(src, form, "a", Path::new("."), &[], &g, &|_| true, &o).unwrap();
        // join continuation lines
        assert!(r.text.lines().all(|l| form == Form::Free || l.chars().count() <= 72), "fixed-form line too long");
        let t = r.text.replace("&\n     &", "").replace("\n     &", "");
        (t, r.units)
    }

    fn probe(src: &str, form: Form, unit: &str) -> String {
        let g = Globals::default();
        let o = Opts { assumed_size: 1, runtime: false, probe: Some(unit.into()), newunit: true };
        let r = instrument(src, form, "a", Path::new("."), &[], &g, &|_| true, &o).unwrap();
        r.text.replace("&\n     &", "").replace("\n     &", "")
    }

    #[test]
    fn loop_probes() {
        let src = "      SUBROUTINE S(N, A, B)
      INTEGER N, I, J
      DOUBLE PRECISION A(N), B(N), T, W(10)
      DO 10 I = 1, N
      DO 10 J = 1, N
         T = A(J)
   10 B(I) = T
      DO20 K = 1, 2
   20 CONTINUE
      DOUBLE = 1.0
      DO I = 1, N
         IF (I .GT. 1) W(1) = A(I)
      END DO
!$OMP PARALLEL DO
      DO 30 I = 1, N
         A(I) = 0
   30 CONTINUE
!$OMP END PARALLEL DO
!$OMP PARALLEL
!$OMP DO
      DO 40 I = 1, N
         A(I) = 1
   40 CONTINUE
!$OMP END DO
!$OMP END PARALLEL
      END
";
        let t = probe(src, Form::Fixed(72), "S");
        // shared termination: one probe after label 10, with the loop's locals
        let p1 = t.find("      CALL ZZRTB('S@4','L')").expect(&t);
        assert!(t[..p1].ends_with("   10 B(I) = T\n"), "{t}");
        let blk = &t[p1..t.find("CALL ZZRTB('S@8','L')").expect(&t)];
        assert!(blk.contains("ZZRTV('~T'") && blk.contains("ZZRTV('B'"), "{blk}");
        assert!(!t.contains("'S@5'"), "inner loop not probed");
        // block DO, local array assigned under logical IF
        let p3 = t.find("      CALL ZZRTB('S@11','L')").expect(&t);
        assert!(t[..p3].ends_with("      END DO\n"), "{t}");
        assert!(t[p3..].contains("ZZRTV('~W'"), "{t}");
        // combined parallel do: after the closing directive; plain parallel region: none
        let p4 = t.find("      CALL ZZRTB('S@15','L')").expect(&t);
        assert!(t[..p4].ends_with("!$OMP END PARALLEL DO\n"), "{t}");
        assert!(!t.contains("'S@21'"), "{t}");
        assert!(!t.contains("DOUBLE'") && !t.contains("'S@10'"), "assignment to DOUBLE is not a loop");
    }

    #[test]
    fn loop_probes_entry_and_scope() {
        // start checkpoint, guard per entry point, labels with leading zeros
        let src = "      SUBROUTINE S(N, A)
      INTEGER N, I
      DOUBLE PRECISION A(N), B, T
      DO 010 I = 1, N
         T = A(I)
   10 A(I) = T
      RETURN
      ENTRY E2(B)
      B = 1
      END
";
        let t = probe(src, Form::Fixed(72), "S");
        let p0 = t.find("CALL ZZRTB('S@0','L')").expect(&t);
        let p4 = t.find("CALL ZZRTB('S@4','L')").expect(&t);
        assert!(t[..p0].trim_end().ends_with("IF(ZZRTEN.EQ.0)THEN") && t[..p4].trim_end().ends_with("IF(ZZRTEN.EQ.0)THEN"), "{t}");
        // same variables at every checkpoint; dummies of other entries not traced
        assert!(t[p0..p4].contains("ZZRTV('~T'") && !t.contains("ZZRTV('~B'"), "{t}");
        let t = probe(src, Form::Fixed(72), "E2");
        let p0 = t.find("CALL ZZRTB('E2@0','L')").expect(&t);
        assert!(t[..p0].trim_end().ends_with("IF(ZZRTEN.EQ.1)THEN"), "{t}");
        let p4 = t.find("CALL ZZRTB('E2@4','L')").expect(&t);
        assert!(!t[p4..t.find("CALL ZZRTB('S','X')").unwrap()].contains("ZZRTV('A'"), "{t}");

        // parallel region opened before the first statement; module variables are not locals
        let src = "module m
  real(8) :: s
contains
subroutine p(n, a)
  integer :: n, i
  real(8) :: a(n), w
  !$omp parallel
  !$omp do
  do i = 1, n
    a(i) = 1
  end do
  !$omp end do
  !$omp end parallel
  do i = 1, n
    w = a(i)
    s = s + w
  end do
end subroutine
end module
";
        let t = probe(src, Form::Free, "P");
        assert!(!t.contains("'P@9'") && t.contains("CALL ZZRTB('P@14','L')"), "{t}");
        assert!(t.contains("ZZRTV('~W'") && !t.contains("ZZRTV('~S'"), "{t}");
    }

    #[test]
    fn fixed_common() {
        let src = "      SUBROUTINE CALC(N, X, F)
      IMPLICIT DOUBLE PRECISION (A-H,O-Z)
      PARAMETER (NX=4)
      DIMENSION X(N), F(*)
      COMMON /STATE/ U(NX), T
      COMMON /CNT/ ICALL
      G(Y) = Y*2.0D0
      IF (N .LE. 0) RETURN
      DO 10 I = 1, N
         X(I) = G(X(I)) + U(1)
   10 CONTINUE
      T = T + 1.0D0
  100 END
";
        let (t, u) = run(src, Form::Fixed(72));
        assert!(t.contains("IMPLICIT DOUBLE PRECISION (A-H,O-Z)\n      INTEGER*4 ZZRTON,ZZRTLU,ZZRTW(1)\n"), "{t}");
        assert!(t.contains("!$OMP THREADPRIVATE(/ZZRT/)"));
        assert!(t.contains("CALL ZZRTB('CALC','E')"));
        assert!(t.contains("CALL ZZRTV('/STATE/U',1_ZZRTK,INT(SIZE(U),ZZRTK),INT(STORAGE_SIZE(U)/8,ZZRTK))\n      IF(ZZRTON.EQ.2)THEN\n      WRITE(ZZRTLU)U\n"));
        // named arrays hashed in slabs
        assert!(t.contains("CALL ZZRTD(ZZRTW,0_ZZRTK,1_ZZRTK,1_ZZRTK)"), "{t}");
        assert!(t.contains("ZZRS1=65536
      DO ZZRT1=LBOUND(U,1),UBOUND(U,1),ZZRS1"), "{t}");
        assert!(t.contains("CALL ZZRTD(TRANSFER((/U(ZZRT1:MIN(ZZRT1+ZZRS1-1,UBOUND(U,1)))/),ZZRTW,INT(SIZE(U(ZZRT1:"), "{t}");
        assert!(t.contains("CALL ZZRTV('N',2_ZZRTK,INT(1,ZZRTK),INT(STORAGE_SIZE(N)/8,ZZRTK))"));
        assert!(t.contains("CALL ZZRTC(TRANSFER(N,ZZRTY,INT(1*(STORAGE_SIZE(N)/8),ZZRTK)),INT(1*(STORAGE_SIZE(N)/8),ZZRTK),3_ZZRTK)"), "{t}");
        assert!(t.contains("'F',1_ZZRTK,INT(SIZE(F(1:(1)+0))"), "assumed size slice");
        assert!(t.contains("      IF(N.LE.0)THEN"));
        assert!(t.contains("100   CONTINUE"));
        let sf = t.find("G(Y) = Y").unwrap();
        assert!(t.find("'CALC','E'").unwrap() > sf);
        assert_eq!(u[0].dims.get("/STATE/U"), Some(&vec![(1, 4)]));
    }

    #[test]
    fn set_before_use_args() {
        let src = "      SUBROUTINE ADAPT(IFM, NO, A, B, C, D)
      LOGICAL IFM
      INTEGER NO
      DOUBLE PRECISION A(4), B, C, D
      IFM = .FALSE.
      NO = 0
      B = B + 1.0D0
      A(1) = 0.0D0
      IF (NO .GT. 0) C = 1.0D0
      D = 2.0D0
      END
";
        let (t, _) = run(src, Form::Fixed(72));
        let e = t.find("ZZRTB('ADAPT','E')").unwrap();
        let blk = &t[e..t[e..].find("ZZRTB('ADAPT','X')").unwrap() + e];
        assert!(!blk.contains("'IFM',") && !blk.contains("'NO',") && !blk.contains("'D',"), "{blk}");
        assert!(blk.contains("'A',") && blk.contains("'B',") && blk.contains("'C',"), "{blk}");
    }

    #[test]
    fn free_module() {
        let src = "module m
  implicit none
  integer, parameter :: dp = kind(1d0)
  real(dp) :: total = 0
  real(dp), allocatable :: buf(:)
  type pt
    real(dp) :: x, y
    integer :: id
  end type
contains
  pure function sq(x) result(y)
    real(dp), intent(in) :: x
    real(dp) :: y
    y = x*x
  end function
  subroutine step(x, y, p, c, f)
    real(dp), intent(inout) :: x(:)
    real(dp), intent(out) :: y
    type(pt) :: p
    complex(dp) :: c
    interface
      subroutine f(a)
        real(8) :: a
      end subroutine
    end interface
    y = sum(x) + p%x
    if (y > 1.0_dp) return
    total = total + y
    x = x + 1
  end subroutine step
end module m
";
        let (t, u) = run(src, Form::Free);
        assert_eq!(u.len(), 1);
        assert!(!t.contains("'SQ'"));
        let e = t.find("ZZRTB('STEP','E')").unwrap();
        let blk = &t[e..t[e..].find("ZZRTB('STEP','X')").unwrap() + e];
        assert!(blk.contains("'X',1_ZZRTK,INT(SIZE(X)"));
        assert!(!blk.contains("'Y',1_"), "intent(out) not traced on entry");
        assert!(blk.contains("'P%X',1_ZZRTK,INT(1,"));
        assert!(blk.contains("'P%ID',2_ZZRTK,INT(1,"));
        assert!(blk.contains("'C',3_ZZRTK,INT(1,"));
        assert!(blk.contains("'M::TOTAL',1_ZZRTK,INT(1,"), "{blk}");
        assert!(!blk.contains("BUF"), "unused module var not traced");
        assert!(t.contains("IF(y > 1.0_dp)THEN"));
        assert!(t.contains("implicit none\n      INTEGER*4 ZZRTON") || t.contains("subroutine step(x, y, p, c, f)\n      INTEGER*4 ZZRTON"));
    }

    #[test]
    fn entry_and_alloc() {
        let src = "      SUBROUTINE A(X)
      REAL X
      REAL, ALLOCATABLE :: W(:)
      LOGICAL OK
      COMMON /C/ OK
      X = X + 1
      RETURN
      ENTRY B(X)
      X = X * 2
      END
";
        let (t, _) = run(src, Form::Fixed(72));
        assert!(t.contains("      GOTO 99999\n      ENTRY B(X)\n      CALL ZZRTB('B','E')"), "{t}");
        assert!(t.contains("      IF(ZZRTLU.NE.0)ZZRTEN=1\n99999 CONTINUE"), "{t}");
        assert!(t.contains("'/C/OK',4_ZZRTK,INT(1,ZZRTK),INT(STORAGE_SIZE(1)/8,ZZRTK))"));
        assert!(!t.contains("RETURN \n      IF(ZZRTEN.EQ.0)THEN\n      CALL ZZRTB('A','X')\n      ENTRY"), "no dead exit after RETURN");
        // exit dispatches on the entry used
        assert!(t.contains("ELSE IF(ZZRTEN.EQ.1)THEN\n      CALL ZZRTB('B','X')"), "{t}");
        assert!(t.contains("      IF(ZZRTLU.NE.0)ZZRTEN=0\n      X = X + 1"), "{t}");
    }

    #[test]
    fn access_and_procedures() {
        let m = "module m
  implicit none
  private
  real, public :: pub
  real :: hid
  type, public :: t
    real :: a
    real, private :: b
  end type
end module
";
        let g = scan_globals(&[(PathBuf::from("m.f90"), m.to_string())], &[], 72);
        let src = "subroutine s(x, f, g, h)
  use m
  type(t) :: x
  interface
    subroutine f(y)
      real :: y
    end subroutine
  end interface
  procedure(real) :: g
  external h
  call f(pub + hid)
  call other(g, h)
end subroutine
";
        let o = Opts { assumed_size: 1, runtime: false, probe: None, newunit: true };
        let r = instrument(src, Form::Free, "a", Path::new("."), &[], &g, &|_| true, &o).unwrap();
        let t = r.text.replace("&\n     &", "");
        assert!(t.contains("'X%A'") && !t.contains("X%B"), "private component: {t}");
        assert!(t.contains("'M::PUB'") && !t.contains("M::HID"), "private module var: {t}");
        for p in ["'F'", "'G'", "'H'"] {
            assert!(!t.contains(p), "procedure dummy {p}: {t}");
        }
        // inside the module, private entities are visible
        let src = format!("{}contains\nsubroutine s2(x)\n  type(t) :: x\n  x%a = hid\nend subroutine\nend module\n", m.replace("end module\n", ""));
        let r = instrument(&src, Form::Free, "a", Path::new("."), &[], &Globals::default(), &|_| true, &o).unwrap();
        let t = r.text.replace("&\n     &", "");
        assert!(t.contains("'X%B'") && t.contains("'M::HID'"), "{t}");
    }

    #[test]
    fn constructs_and_if_return() {
        let src = "subroutine s(x, y, c)
  real :: x, y(3)
  character(*) :: c
  associate (x => y(1))
    if (x > 0) return
  end associate
  block
    real :: y
    y = 1
    if (c == 'a  b') return
  end block
end subroutine
";
        let (t, _) = run(src, Form::Free);
        let first = t.find("IF(x > 0)THEN").expect(&t);
        let blk = &t[first..t.find("RETURN").unwrap()];
        assert!(!blk.contains("ZZRTV('X'") && blk.contains("ZZRTV('Y'"), "associate shadows X: {blk}");
        let second = t.find("IF(c == 'a  b')THEN").expect(&t);
        let blk = &t[second..];
        let blk = &blk[..blk.find("RETURN").unwrap()];
        assert!(blk.contains("ZZRTV('X'") && !blk.contains("ZZRTV('Y'"), "block shadows Y: {blk}");
    }

    #[test]
    fn omp_directive() {
        let src = "subroutine s(x, n)
  integer :: n, i
  real(8) :: x(n)
  !$omp parallel do
  do i = 1, n
    x(i) = x(i) + 1
  end do
  !$omp end parallel do
end subroutine
";
        let (t, _) = run(src, Form::Free);
        let e = t.find("ZZRTB('S','E')").unwrap();
        assert!(e < t.find("!$omp parallel do").unwrap(), "{t}");
        assert!(t.find("ZZRTB('S','X')").unwrap() > t.find("!$omp end parallel do").unwrap(), "{t}");
    }

    #[test]
    fn semicolons() {
        let src = "subroutine s(x, y)
  real :: x; real :: y
  if (x < 0) return; y = 1
  x = 2 ! a; b
end subroutine
";
        let (t, _) = run(src, Form::Free);
        assert!(t.contains("CALL ZZRTV('Y',1_ZZRTK"), "decl after ';': {t}");
        assert!(t.contains("RETURN 
      ENDIF
  y = 1
"), "{t}");
        assert!(t.contains("x = 2 ! a; b"));
        // ';' inside a string continued over lines
        let src = "subroutine s(x)
  character(20) :: c
  real :: x
  c = 'ab; &
  &cd'; x = 1
end subroutine
";
        let lines = src_lines(src, Form::Free);
        assert_eq!(lines[3], "  c = 'ab; &");
        assert_eq!(&lines[4..6], ["  &cd'", "  x = 1"]);
        let lines = src_lines("  c = 'ab; &\n\n  ! note\n  &c;d'\n", Form::Free);
        assert_eq!(lines[3], "  &c;d'");
    }

    #[test]
    fn wide_fixed_and_include_implicit() {
        let dir = std::env::temp_dir().join(format!("zure_inc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("imp.inc"), "      IMPLICIT NONE
      INTEGER N
").unwrap();
        let src = "      SUBROUTINE S(N)
      INCLUDE 'imp.inc'
      N = 1
      END
";
        let g = Globals::default();
        let o = Opts { assumed_size: 1, runtime: false, probe: None, newunit: true };
        let r = instrument(src, Form::Fixed(72), "a", &dir, &[], &g, &|_| true, &o).unwrap();
        assert!(r.text.contains("INCLUDE 'imp.inc'
      INTEGER*4 ZZRTON"), "{}", r.text);
        let long = format!("      X = 1.0{}+ Y", " ".repeat(70));
        let w = |f: &[&str]| fixed_width(&f.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(w(&["-ffixed-line-length-132"]), 132);
        assert_eq!(w(&["-ffixed-line-length=none"]), usize::MAX);
        assert_eq!(w(&["-extend-source", "80", "-O2"]), 80);
        assert_eq!(w(&["-extend_source"]), 132);
        assert_eq!(w(&["-O2"]), 72);
        let wide = statements(&[long.clone()], Form::Fixed(132))[0].ns.clone();
        assert!(wide.ends_with("+Y"), "{wide}");
        assert!(!statements(&[long], Form::Fixed(72))[0].ns.contains('Y'));
    }

    #[test]
    fn runtime_columns() {
        let r = runtime(false);
        assert!(!r.contains("NEWUNIT") && r.contains("OPEN(UNIT=LU,"), "{r}");
        for l in RUNTIME.lines().chain(r.lines()) {
            assert!(l.chars().count() <= 72, "{l}");
        }
    }
}
