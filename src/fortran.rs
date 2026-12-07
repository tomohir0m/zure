//! Minimal Fortran source analysis and trace instrumentation.
//! Handles fixed form (F77) and free form, COMMON blocks, INCLUDE and implicit typing.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const TRACE_UNIT: u32 = 7431;
const FMT_REAL: &str = "(A,*(1X,ES26.17E3))";
const FMT_INT: &str = "(A,*(1X,I0))";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Form {
    Fixed,
    Free,
}

pub fn form_of(p: &Path) -> Form {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "f" | "for" | "ftn" | "f77" | "fpp" => Form::Fixed,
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
            Form::Fixed => {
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
                        let line: Vec<char> = chars.into_iter().take(72).collect();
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    Int,
    Real,
    Other,
}

fn type_spec(s: &str) -> Option<(Ty, usize)> {
    const T: [(&str, Ty); 8] = [
        ("DOUBLEPRECISION", Ty::Real),
        ("DOUBLECOMPLEX", Ty::Real),
        ("INTEGER", Ty::Int),
        ("REAL", Ty::Real),
        ("COMPLEX", Ty::Real),
        ("LOGICAL", Ty::Other),
        ("CHARACTER", Ty::Other),
        ("BYTE", Ty::Other),
    ];
    let b = s.as_bytes();
    for (k, t) in T {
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
            return Some((t, n.min(s.len())));
        }
    }
    for k in ["TYPE(", "CLASS("] {
        if s.starts_with(k) {
            return Some((Ty::Other, (match_paren(s, k.len() - 1) + 1).min(s.len())));
        }
    }
    None
}

// ---------- program units ----------

#[derive(Debug, Default, Clone)]
struct Decl {
    ty: Option<Ty>,
    dims: Option<String>,
    intent_out: bool,
    skip: bool,
    external: bool,
    param: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Program,
    Module,
    Sub,
    Func,
    Other,
}

#[derive(Debug, Clone)]
enum Ret {
    Plain(String),
    If { cond: String, alt: String },
}

#[derive(Debug)]
struct Unit {
    kind: Kind,
    name: String,
    args: Vec<String>,
    result: Option<String>,
    header_ty: Option<Ty>,
    pure_: bool,
    header: Option<usize>,
    first_exec: Option<usize>,
    contains: Option<usize>,
    end: Option<usize>,
    returns: Vec<(usize, Ret)>,
    decls: HashMap<String, Decl>,
    implicit: [Option<Ty>; 26],
    commons: Vec<(String, String)>,
    params: HashMap<String, i64>,
    in_spec: bool,
    func_like: HashSet<String>,
}

fn default_implicit() -> [Option<Ty>; 26] {
    let mut a = [Some(Ty::Real); 26];
    for c in b'I'..=b'N' {
        a[(c - b'A') as usize] = Some(Ty::Int);
    }
    a
}

impl Unit {
    fn new(kind: Kind, name: String, header: Option<usize>) -> Self {
        Unit {
            kind,
            name,
            args: vec![],
            result: None,
            header_ty: None,
            pure_: false,
            header,
            first_exec: None,
            contains: None,
            end: None,
            returns: vec![],
            decls: HashMap::new(),
            implicit: default_implicit(),
            commons: vec![],
            params: HashMap::new(),
            in_spec: true,
            func_like: HashSet::new(),
        }
    }

    fn decl(&mut self, n: &str) -> &mut Decl {
        self.decls.entry(n.to_string()).or_default()
    }

    fn ty_of(&self, n: &str) -> Option<Ty> {
        if let Some(t) = self.decls.get(n).and_then(|d| d.ty) {
            return Some(t);
        }
        let c = n.bytes().next()?;
        if c.is_ascii_uppercase() {
            self.implicit[(c - b'A') as usize]
        } else {
            None
        }
    }

    fn has_dims(&self, n: &str) -> bool {
        self.decls.get(n).map_or(false, |d| d.dims.is_some())
    }
}

struct Header {
    kind: Kind,
    name: String,
    args: Vec<String>,
    result: Option<String>,
    ty: Option<Ty>,
    pure_: bool,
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
    };
    if let Some(r) = ns.strip_prefix("PROGRAM") {
        return Some(h(Kind::Program, ident(r)));
    }
    if ns.starts_with("BLOCKDATA") {
        return Some(h(Kind::Other, "BLOCKDATA"));
    }
    if ns.starts_with("SUBMODULE(") {
        return Some(h(Kind::Module, "SUBMODULE"));
    }
    if let Some(r) = ns.strip_prefix("MODULEPROCEDURE") {
        return Some(h(Kind::Other, ident(r)));
    }
    let mut s = ns;
    let mut ty = None;
    let mut pure_ = false;
    'outer: loop {
        for kw in ["RECURSIVE", "NON_RECURSIVE", "PURE", "IMPURE", "ELEMENTAL", "MODULE"] {
            if let Some(r) = s.strip_prefix(kw) {
                if kw == "PURE" || kw == "ELEMENTAL" {
                    pure_ = true;
                }
                if kw == "IMPURE" {
                    pure_ = false;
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
    let mut args = vec![];
    let mut result = None;
    if after.starts_with('(') {
        let close = match_paren(after, 0);
        args = split_top(&after[1..close], b',')
            .into_iter()
            .map(|a| a.to_string())
            .filter(|a| !a.is_empty())
            .collect();
        let tail = &after[close + 1..];
        if let Some(p) = tail.find("RESULT(") {
            result = Some(ident(&tail[p + 7..]).to_string());
        }
    } else if kind == Kind::Func {
        return None;
    }
    Some(Header { kind, name: name.to_string(), args, result, ty, pure_ })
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
    ns.starts_with("TYPE")
        && !ns.starts_with("TYPE(")
        && !ns.starts_with("TYPEIS")
        && !has_top_eq(ns)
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
            if ns[close + 1..].starts_with('=')
                && !u.has_dims(name)
                && !u.args.iter().any(|a| a == name)
            {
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

fn apply_spec(u: &mut Unit, ns: &str, ctx: &Ctx) {
    if let Some(rest) = ns.strip_prefix("IMPLICIT") {
        if rest.starts_with("NONE") {
            u.implicit = [None; 26];
            return;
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
                    u.implicit[(c - b'A') as usize] = ty;
                }
            }
        }
        return;
    }
    if let Some((ty, n)) = type_spec(ns) {
        let rest = &ns[n..];
        let (attrs, ents) = if let Some(r) = rest.strip_prefix(',') {
            match r.find("::") {
                Some(p) => (&r[..p], &r[p + 2..]),
                None => (r, ""),
            }
        } else {
            ("", rest.strip_prefix("::").unwrap_or(rest))
        };
        let mut adims = None;
        let (mut out, mut skip, mut param, mut ext) = (false, false, false, false);
        for a in split_top(attrs, b',') {
            if let Some(d) = a.strip_prefix("DIMENSION(") {
                adims = Some(d[..d.len().saturating_sub(1)].to_string());
            } else if a == "INTENT(OUT)" {
                out = true;
            } else if a == "ALLOCATABLE" || a == "POINTER" || a == "OPTIONAL" {
                skip = true;
            } else if a == "PARAMETER" {
                param = true;
            } else if a == "EXTERNAL" {
                ext = true;
            }
        }
        for e in split_top(ents, b',') {
            let (name, dims, init) = parse_entity(e);
            if name.is_empty() {
                continue;
            }
            if param {
                if let Some(v) = init.as_deref().and_then(|v| v.parse::<i64>().ok()) {
                    u.params.insert(name.clone(), v);
                }
            }
            let d = u.decl(&name);
            d.ty = Some(ty);
            if dims.is_some() {
                d.dims = dims;
            } else if adims.is_some() {
                d.dims = adims.clone();
            }
            d.intent_out |= out;
            d.skip |= skip;
            d.param |= param;
            d.external |= ext;
        }
        return;
    }
    if let Some(rest) = ns.strip_prefix("DIMENSION") {
        let rest = rest.strip_prefix("::").unwrap_or(rest);
        for e in split_top(rest, b',') {
            let (name, dims, _) = parse_entity(e);
            if !name.is_empty() && dims.is_some() {
                u.decl(&name).dims = dims;
            }
        }
        return;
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
            // segment until next top-level '/'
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
        return;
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
        return;
    }
    if let Some(rest) = ns.strip_prefix("EXTERNAL") {
        for n in names_after(rest) {
            u.decl(&n).external = true;
        }
        return;
    }
    if let Some(rest) = ns.strip_prefix("INTENT(") {
        let c = rest.find(')').unwrap_or(0);
        let out = &rest[..c] == "OUT";
        for n in names_after(&rest[c + 1..]) {
            u.decl(&n).intent_out |= out;
        }
        return;
    }
    for kw in ["ALLOCATABLE", "POINTER", "OPTIONAL"] {
        if let Some(rest) = ns.strip_prefix(kw) {
            for n in names_after(rest) {
                u.decl(&n).skip = true;
            }
            return;
        }
    }
    if let Some(rest) = ns.strip_prefix("INCLUDE") {
        let q = rest.chars().next().unwrap_or('\'');
        let name: String = rest.chars().skip(1).take_while(|&c| c != q).collect();
        if ctx.depth > 8 || name.is_empty() {
            return;
        }
        let cands = std::iter::once(ctx.dir.join(&name))
            .chain(ctx.incdirs.iter().map(|d| d.join(&name)));
        for p in cands {
            if let Ok(text) = std::fs::read(&p) {
                let text = String::from_utf8_lossy(&text);
                let lines: Vec<String> = text.lines().map(str::to_string).collect();
                let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                let form = match ext.as_str() {
                    "f" | "for" | "f77" | "ftn" => Form::Fixed,
                    "f90" | "f95" | "f03" | "f08" => Form::Free,
                    _ => ctx.form,
                };
                let sub = Ctx {
                    dir: p.parent().map(Path::to_path_buf).unwrap_or_default(),
                    incdirs: ctx.incdirs,
                    form,
                    depth: ctx.depth + 1,
                };
                for st in statements(&lines, form) {
                    if let Class::Spec = classify(&st.ns, u) {
                        apply_spec(u, &st.ns, &sub);
                    }
                }
                return;
            }
        }
    }
}

fn scan_exec(u: &mut Unit, si: usize, ns: &str) {
    let alt_ok = |r: &str| r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    if !has_top_eq(ns) {
        if let Some(r) = ns.strip_prefix("RETURN") {
            if alt_ok(r) {
                u.returns.push((si, Ret::Plain(r.to_string())));
            }
        } else if ns.starts_with("IF(") {
            let c = match_paren(ns, 2);
            if let Some(r) = ns[c + 1..].strip_prefix("RETURN") {
                if alt_ok(r) {
                    u.returns.push((si, Ret::If { cond: ns[3..c].to_string(), alt: r.to_string() }));
                }
            }
        }
    }
    // identifiers used with call syntax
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
        if c.is_ascii_alphabetic() && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) {
            let id = ident(&ns[i..]);
            let end = i + id.len();
            if end < b.len() && b[end] == b'(' {
                u.func_like.insert(id.to_string());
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

fn analyze(lines: &[String], form: Form, ctx: &Ctx) -> (Vec<Stmt>, Vec<Unit>) {
    let stmts = statements(lines, form);
    let mut stack: Vec<Unit> = Vec::new();
    let mut done: Vec<Unit> = Vec::new();
    let mut iface = 0usize;
    let mut in_type = false;
    for (si, st) in stmts.iter().enumerate() {
        let ns = st.ns.as_str();
        if in_type {
            if ns.starts_with("ENDTYPE") {
                in_type = false;
            }
            continue;
        }
        if iface > 0 {
            if ns.starts_with("ENDINTERFACE") {
                iface -= 1;
            } else if is_iface_start(ns) {
                iface += 1;
            }
            continue;
        }
        if let Some(h) = parse_header(ns) {
            let mut u = Unit::new(h.kind, h.name, Some(si));
            u.args = h.args;
            u.result = h.result;
            u.header_ty = h.ty;
            u.pure_ = h.pure_;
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
            stack.push(Unit::new(Kind::Program, "MAIN".into(), None));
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
                in_type = true;
                continue;
            }
            match classify(ns, u) {
                Class::Spec => {
                    apply_spec(u, ns, ctx);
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
    // unterminated units are ignored
    (stmts, done)
}

// ---------- instrumentation ----------

#[derive(Debug, Clone)]
struct TVar {
    label: String,
    expr: String,
    ty: Ty,
    dims: Option<String>,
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

fn traced(u: &Unit) -> (Vec<TVar>, Vec<TVar>) {
    let mut entry = Vec::new();
    let mut exit = Vec::new();
    let ok = |n: &str| -> Option<(Ty, Option<String>)> {
        let d = u.decls.get(n).cloned().unwrap_or_default();
        if d.external || d.skip || d.param {
            return None;
        }
        let ty = u.ty_of(n)?;
        if ty == Ty::Other {
            return None;
        }
        if d.dims.is_none() && u.func_like.contains(n) {
            return None;
        }
        if d.dims.as_deref().map_or(false, assumed_size) {
            return None;
        }
        Some((ty, d.dims))
    };
    for a in &u.args {
        if a == "*" {
            continue;
        }
        if let Some((ty, dims)) = ok(a) {
            let v = TVar { label: a.clone(), expr: a.clone(), ty, dims };
            if !u.decls.get(a).map_or(false, |d| d.intent_out) {
                entry.push(v.clone());
            }
            exit.push(v);
        }
    }
    for (blk, n) in &u.commons {
        if u.args.contains(n) {
            continue;
        }
        if let Some((ty, dims)) = ok(n) {
            let v = TVar { label: format!("/{blk}/{n}"), expr: n.clone(), ty, dims };
            entry.push(v.clone());
            exit.push(v);
        }
    }
    if u.kind == Kind::Func {
        let r = u.result.clone().unwrap_or_else(|| u.name.clone());
        let d = u.decls.get(&r).cloned().unwrap_or_default();
        let ty = d.ty.or(u.header_ty).or_else(|| u.ty_of(&r));
        if let Some(ty) = ty.filter(|t| *t != Ty::Other) {
            if !d.skip {
                exit.push(TVar { label: format!("={r}"), expr: r, ty, dims: d.dims });
            }
        }
    }
    (entry, exit)
}

pub fn emit(form: Form, label: Option<&str>, text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    match form {
        Form::Fixed => {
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

fn trace_block(form: Form, unit: &str, tag: char, vars: &[TVar]) -> Vec<String> {
    let mut v = emit(form, None, &format!("IF(ZURE_B('{unit}','{tag}'))THEN"));
    for t in vars {
        let fmt = if t.ty == Ty::Int { FMT_INT } else { FMT_REAL };
        v.extend(emit(form, None, &format!("WRITE({TRACE_UNIT},'{fmt}')'{}',{}", t.label, t.expr)));
    }
    v.extend(emit(form, None, "ENDIF"));
    v
}

fn strip_label(form: Form, line: &str) -> String {
    match form {
        Form::Fixed => {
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

pub struct Instrumented {
    pub text: String,
    pub units: Vec<UnitInfo>,
}

/// Instrument all non-pure subroutines/functions whose name passes `filter`.
pub fn instrument(
    src: &Path,
    rel: &str,
    incdirs: &[PathBuf],
    filter: &dyn Fn(&str) -> bool,
) -> Result<Instrumented> {
    let raw = std::fs::read(src).with_context(|| format!("read {}", src.display()))?;
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let form = form_of(src);
    let ctx = Ctx {
        dir: src.parent().map(Path::to_path_buf).unwrap_or_default(),
        incdirs,
        form,
        depth: 0,
    };
    let (stmts, units) = analyze(&lines, form, &ctx);

    let mut before: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut after: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut replace: BTreeMap<usize, (usize, Vec<String>)> = BTreeMap::new();
    let mut infos = Vec::new();

    for u in &units {
        if !matches!(u.kind, Kind::Sub | Kind::Func) || u.pure_ || !filter(&u.name) {
            continue;
        }
        let (Some(h), Some(end)) = (u.header, u.end) else { continue };
        let (ev, xv) = traced(u);
        let mut dims = BTreeMap::new();
        for v in ev.iter().chain(&xv) {
            if let Some(d) = v.dims.as_deref().and_then(|d| const_dims(d, &u.params)) {
                dims.insert(v.label.clone(), d);
            }
        }
        infos.push(UnitInfo { name: u.name.clone(), file: rel.to_string(), dims });

        after.entry(stmts[h].last).or_default().extend(emit(form, None, "USE ZURE_RT"));
        let exit_at = u.contains.unwrap_or(end);
        let entry_at = u.first_exec.unwrap_or(exit_at);
        before.entry(stmts[entry_at].first).or_default().extend(trace_block(form, &u.name, 'E', &ev));
        let xb = trace_block(form, &u.name, 'X', &xv);

        for (si, r) in &u.returns {
            let st = &stmts[*si];
            let lab = st.label.as_deref();
            let mut out = Vec::new();
            match r {
                Ret::Plain(alt) => {
                    if lab.is_some() {
                        out.extend(emit(form, lab, "CONTINUE"));
                    }
                    out.extend(xb.clone());
                    out.extend(emit(form, None, &format!("RETURN {alt}")));
                }
                Ret::If { cond, alt } => {
                    out.extend(emit(form, lab, &format!("IF({cond})THEN")));
                    out.extend(xb.clone());
                    out.extend(emit(form, None, &format!("RETURN {alt}")));
                    out.extend(emit(form, None, "ENDIF"));
                }
            }
            replace.insert(st.first, (st.last, out));
        }

        let st = &stmts[exit_at];
        if u.contains.is_none() && st.label.is_some() {
            let mut out = emit(form, st.label.as_deref(), "CONTINUE");
            out.extend(xb);
            out.push(strip_label(form, &lines[st.first]));
            for l in &lines[st.first + 1..=st.last] {
                out.push(l.clone());
            }
            replace.insert(st.first, (st.last, out));
        } else {
            before.entry(st.first).or_default().extend(xb);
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
    Ok(Instrumented { text: out, units: infos })
}

/// Runtime support module, compiled before instrumented sources.
pub const RUNTIME: &str = r#"module zure_rt
  implicit none
  logical, save :: zure_open = .false., zure_full = .false.
  integer(8), save :: zure_n = 0, zure_lim = 0
contains
  logical function zure_b(name, tag)
    character(*), intent(in) :: name, tag
    character(len=1024) :: path, buf
    integer :: l, st
    zure_b = .false.
    if (zure_full) return
    if (.not. zure_open) then
      call get_environment_variable('ZURE_TRACE', path, l, st)
      if (st /= 0 .or. l == 0) path = 'zure.trace'
      call get_environment_variable('ZURE_TRACE_LIMIT', buf, l, st)
      if (st == 0 .and. l > 0) read(buf, *) zure_lim
      open(7431, file=trim(path), status='replace', action='write', form='formatted')
      zure_open = .true.
    end if
    zure_n = zure_n + 1
    if (zure_lim > 0 .and. zure_n > zure_lim) then
      write(7431, '(A)') '@L'
      close(7431)
      zure_full = .true.
      return
    end if
    write(7431, '(A,A,1X,A)') '@', tag, name
    zure_b = .true.
  end function zure_b
end module zure_rt
"#;

/// Order sources so that modules are compiled before their users.
pub fn module_order(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut defs: HashMap<String, usize> = HashMap::new();
    let mut uses: Vec<Vec<String>> = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let text = std::fs::read(f).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        let mut u = Vec::new();
        for st in statements(&lines, form_of(f)) {
            let ns = st.ns.as_str();
            if let Some(r) = ns.strip_prefix("MODULE") {
                if !r.starts_with("PROCEDURE")
                    && !r.starts_with("SUBROUTINE")
                    && !r.starts_with("FUNCTION")
                    && !has_top_eq(ns)
                {
                    defs.insert(ident(r).to_string(), i);
                }
            } else if let Some(r) = ns.strip_prefix("USE") {
                let r = r.strip_prefix(",INTRINSIC::").or_else(|| r.strip_prefix(",NON_INTRINSIC::")).unwrap_or(r);
                let r = r.strip_prefix("::").unwrap_or(r);
                u.push(ident(r).to_string());
            }
        }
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
    order.into_iter().map(|i| files[i].clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str, form: Form) -> (String, Vec<UnitInfo>) {
        let dir = std::env::temp_dir().join(format!("zure_t_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(if form == Form::Fixed { "a.f" } else { "a.f90" });
        std::fs::write(&p, src).unwrap();
        let r = instrument(&p, "a", &[], &|_| true).unwrap();
        (r.text, r.units)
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
        let (t, u) = run(src, Form::Fixed);
        assert!(t.contains("      USE ZURE_RT
      IMPLICIT"), "{t}");
        assert!(t.contains("IF(ZURE_B('CALC','E'))THEN"));
        assert!(t.contains("WRITE(7431,'(A,*(1X,ES26.17E3))')'/STATE/U',U"));
        assert!(t.contains("WRITE(7431,'(A,*(1X,I0))')'N',N"));
        assert!(t.contains("WRITE(7431,'(A,*(1X,I0))')'/CNT/ICALL',ICALL"));
        assert!(!t.contains("'F',F"), "assumed size skipped");
        assert!(t.contains("      IF(N.LE.0)THEN"));
        assert!(t.contains("100   CONTINUE"));
        // entry block must come after statement function
        let sf = t.find("G(Y) = Y").unwrap();
        let e = t.find("'CALC','E'").unwrap();
        assert!(e > sf);
        assert_eq!(u[0].dims.get("/STATE/U"), Some(&vec![(1, 4)]));
        for l in t.lines() {
            assert!(l.chars().count() <= 72, "{l}");
        }
    }

    #[test]
    fn free_module() {
        let src = "\
module m
  implicit none
  integer, parameter :: dp = kind(1d0)
contains
  pure function sq(x) result(y)
    real(dp), intent(in) :: x
    real(dp) :: y
    y = x*x
  end function
  subroutine step(x, y, f)
    real(dp), intent(inout) :: x(:)
    real(dp), intent(out) :: y
    interface
      subroutine f(a)
        real(8) :: a
      end subroutine
    end interface
    y = sum(x)
    if (y > 1.0_dp) return
    x = x + 1
  end subroutine step
end module m
";
        let (t, u) = run(src, Form::Free);
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].name, "STEP");
        assert!(!t.contains("'SQ'"));
        let e = t.find("ZURE_B('STEP','E')").unwrap();
        let blk = &t[e..t[e..].find("ENDIF").unwrap() + e];
        assert!(blk.contains("'X',X"));
        assert!(!blk.contains("'Y',Y"), "intent(out) not traced on entry");
        assert!(t.contains("IF(Y>1.0_DP)THEN"));
        assert_eq!(t.matches("ZURE_B('STEP','X')").count(), 2);
    }
}
