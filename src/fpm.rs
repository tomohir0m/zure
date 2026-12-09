//! Reading an fpm (Fortran Package Manager) manifest for `zure init`.

use anyhow::{Context, Result};
use std::path::Path;

/// What `zure init` needs from fpm.toml.
#[derive(Debug, Default, PartialEq)]
pub struct Fpm {
    pub name: String,
    /// source globs: the library and the chosen program
    pub sources: Vec<String>,
    pub include: Vec<String>,
    /// executable to compare
    pub exe: String,
    /// other executables of the package
    pub others: Vec<String>,
    /// dependencies: built by fpm itself
    pub deps: Vec<String>,
    pub link: Vec<String>,
}

const EXTS: [&str; 12] = ["f90", "F90", "f", "F", "f95", "F95", "f03", "F03", "f08", "F08", "for", "FOR"];

fn strs(v: Option<&toml::Value>) -> Vec<String> {
    match v {
        Some(toml::Value::String(s)) => vec![s.clone()],
        Some(toml::Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![],
    }
}

/// Glob of every Fortran file under `dir` with an extension present there.
fn tree_globs(root: &Path, dir: &str) -> Vec<String> {
    EXTS.iter()
        .map(|e| format!("{dir}/**/*.{e}"))
        .filter(|g| glob::glob(&root.join(g).to_string_lossy().replace('\\', "/")).map(|mut x| x.next().is_some()).unwrap_or(false))
        .collect()
}

/// Read `fpm.toml` in `root`, if there is one.
pub fn read(root: &Path) -> Result<Option<Fpm>> {
    let p = root.join("fpm.toml");
    if !p.is_file() {
        return Ok(None);
    }
    let t: toml::Table = std::fs::read_to_string(&p)?.parse().with_context(|| format!("{}", p.display()))?;
    let get = |k: &str| t.get(k).and_then(|v| v.as_table());
    let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("project").to_string();
    let lib = get("library");
    let src = lib.and_then(|l| l.get("source-dir")).and_then(|v| v.as_str()).unwrap_or("src");
    let mut f = Fpm { name: name.clone(), ..Default::default() };
    f.sources = tree_globs(root, src);
    let inc = strs(lib.and_then(|l| l.get("include-dir")));
    f.include = if inc.is_empty() { vec!["include".into()].into_iter().filter(|d| root.join(d).is_dir()).collect() } else { inc };
    // executables: listed, else every program file in app/
    let mut exes: Vec<(String, String)> = Vec::new();
    if let Some(a) = t.get("executable").and_then(|v| v.as_array()) {
        for e in a.iter().filter_map(|e| e.as_table()) {
            let n = e.get("name").and_then(|v| v.as_str()).unwrap_or(&name).to_string();
            let d = e.get("source-dir").and_then(|v| v.as_str()).unwrap_or("app");
            let m = e.get("main").and_then(|v| v.as_str()).unwrap_or("main.f90");
            exes.push((n, format!("{d}/{m}")));
        }
    } else if root.join("app").is_dir() {
        let mut v: Vec<_> = std::fs::read_dir(root.join("app"))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.rsplit_once('.').is_some_and(|(_, e)| EXTS.contains(&e)))
            .collect();
        v.sort();
        // app/main.f90 is named after the package
        if let Some(i) = v.iter().position(|n| n.starts_with("main.")) {
            let m = v.remove(i);
            v.insert(0, m);
        }
        for m in v {
            let n = if m.starts_with("main.") { name.clone() } else { m.rsplit_once('.').unwrap().0.to_string() };
            exes.push((n, format!("app/{m}")));
        }
    }
    if let Some((n, m)) = exes.first() {
        f.exe = n.clone();
        f.sources.push(m.clone());
    }
    f.others = exes.iter().skip(1).map(|e| e.0.clone()).collect();
    f.deps = get("dependencies").map(|d| d.keys().cloned().collect()).unwrap_or_default();
    f.link = strs(get("build").and_then(|b| b.get("link")));
    Ok(Some(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest() {
        let d = std::env::temp_dir().join(format!("zure_fpm_{}", std::process::id()));
        std::fs::create_dir_all(d.join("src/sub")).unwrap();
        std::fs::create_dir_all(d.join("app")).unwrap();
        std::fs::write(d.join("src/a.f90"), "").unwrap();
        std::fs::write(d.join("src/sub/b.F90"), "").unwrap();
        std::fs::write(d.join("app/main.f90"), "").unwrap();
        std::fs::write(d.join("app/tool.f90"), "").unwrap();
        std::fs::write(d.join("fpm.toml"), "name = \"heat\"\n[build]\nlink = [\"lapack\", \"blas\"]\n").unwrap();
        let f = read(&d).unwrap().unwrap();
        assert_eq!(f.sources, vec!["src/**/*.f90", "src/**/*.F90", "app/main.f90"]);
        assert_eq!((f.exe.as_str(), f.others.clone(), f.link.clone()), ("heat", vec!["tool".to_string()], vec!["lapack".to_string(), "blas".to_string()]));
        assert!(f.deps.is_empty() && f.include.is_empty());
        std::fs::write(
            d.join("fpm.toml"),
            "name = \"heat\"\n[dependencies]\nstdlib = \"*\"\n[[executable]]\nname = \"run\"\nsource-dir = \"prog\"\nmain = \"run.f90\"\n",
        )
        .unwrap();
        let f = read(&d).unwrap().unwrap();
        assert_eq!((f.exe.as_str(), f.sources.last().unwrap().as_str(), f.deps.clone()), ("run", "prog/run.f90", vec!["stdlib".to_string()]));
        std::fs::remove_dir_all(&d).ok();
    }
}
