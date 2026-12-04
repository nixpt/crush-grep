//! crush-grep-plugin: a Crush host-approved native plugin wrapping ripgrep's
//! library crates (`grep-regex`, `grep-searcher`, `ignore`).
//!
//! # Sandbox boundary
//!
//! Native code runs in the host process and BYPASSES Crush's `--fs-root`.
//! Every export therefore canonicalizes `root` and refuses (`ok:false`) any
//! root that is not inside the allowed base: env `CRUSH_GREP_ROOT`
//! (canonicalized), or the process cwd when unset. The walker never follows
//! symlinks, so a link inside the tree cannot lead out of it.
//!
//! # ABI
//!
//! Only strings cross the boundary. Results are JSON strings held in a
//! thread-local buffer that stays valid until the next call on that thread.

use crush_ffi::{CrushPlugin, CrushPluginExport, FfiString, FfiType, FfiValue, FfiValueData};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{sinks::UTF8, BinaryDetection, SearcherBuilder};
use ignore::{overrides::OverrideBuilder, WalkBuilder};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    ffi::CString,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_MAX_MATCHES: usize = 1000;

thread_local! {
    static RETURN_BUFFER: RefCell<CString> = RefCell::new(CString::default());
}

struct Opts {
    globs: Vec<String>,
    ignore_case: bool,
    hidden: bool,
    max_matches: usize,
}

fn parse_opts(raw: &str) -> Result<Opts, String> {
    let v: Value = if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(raw).map_err(|e| format!("invalid opts json: {e}"))?
    };
    let empty = serde_json::Map::new();
    let obj = match &v {
        Value::Object(o) => o,
        Value::Null => &empty,
        _ => return Err("opts must be a JSON object".into()),
    };
    let flag = |k: &str| -> Result<bool, String> {
        match obj.get(k) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            _ => Err(format!("opts.{k} must be a bool")),
        }
    };
    let globs = match obj.get("glob") {
        None | Some(Value::Null) => vec![],
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|g| {
                g.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "opts.glob entries must be strings".to_string())
            })
            .collect::<Result<_, _>>()?,
        _ => return Err("opts.glob must be an array of strings".into()),
    };
    let max_matches = match obj.get("max_matches") {
        None | Some(Value::Null) => DEFAULT_MAX_MATCHES,
        Some(v) => v
            .as_u64()
            .ok_or("opts.max_matches must be a non-negative integer")? as usize,
    };
    Ok(Opts {
        globs,
        ignore_case: flag("ignore_case")?,
        hidden: flag("hidden")?,
        max_matches,
    })
}

/// Canonicalize `root` and check it lies inside the allowed base.
fn resolve_root(root: &str) -> Result<PathBuf, String> {
    let base = match std::env::var_os("CRUSH_GREP_ROOT") {
        Some(b) if !b.is_empty() => PathBuf::from(b),
        _ => std::env::current_dir().map_err(|e| format!("cannot read cwd: {e}"))?,
    };
    let base = base
        .canonicalize()
        .map_err(|e| format!("cannot resolve allowed base {}: {e}", base.display()))?;
    let root = Path::new(root)
        .canonicalize()
        .map_err(|e| format!("cannot resolve root {root}: {e}"))?;
    if !root.starts_with(&base) {
        return Err(format!(
            "root {} is outside the allowed base {} (set CRUSH_GREP_ROOT)",
            root.display(),
            base.display()
        ));
    }
    Ok(root)
}

fn walker(root: &Path, opts: &Opts) -> Result<ignore::Walk, String> {
    let mut wb = WalkBuilder::new(root);
    wb.hidden(!opts.hidden)
        .follow_links(false)
        .require_git(false)
        .git_global(false)
        .sort_by_file_path(|a, b| a.cmp(b));
    if !opts.globs.is_empty() {
        let mut ob = OverrideBuilder::new(root);
        for g in &opts.globs {
            ob.add(g).map_err(|e| format!("bad glob {g:?}: {e}"))?;
        }
        wb.overrides(ob.build().map_err(|e| format!("bad glob set: {e}"))?);
    }
    Ok(wb.build())
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

fn do_grep(pattern: &str, root: &str, opts: &str) -> Result<Value, String> {
    let opts = parse_opts(opts)?;
    let root = resolve_root(root)?;
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(opts.ignore_case)
        .build(pattern)
        .map_err(|e| format!("bad regex: {e}"))?;
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(0))
        .build();
    let mut matches = vec![];
    let mut files = 0usize;
    let mut truncated = false;
    for entry in walker(&root, &opts)? {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        files += 1;
        let path = rel(&root, entry.path());
        // Unreadable / non-UTF-8 files are skipped, like rg does.
        let _ = searcher.search_path(
            &matcher,
            entry.path(),
            UTF8(|line, text| {
                if matches.len() >= opts.max_matches {
                    truncated = true;
                    return Ok(false);
                }
                matches.push(json!({
                    "path": path,
                    "line": line,
                    "text": text.trim_end_matches(['\n', '\r']),
                }));
                Ok(true)
            }),
        );
        if truncated {
            break;
        }
    }
    Ok(json!({"ok": true, "matches": matches, "files_searched": files, "truncated": truncated}))
}

fn do_walk(root: &str, opts: &str) -> Result<Value, String> {
    let opts = parse_opts(opts)?;
    let root = resolve_root(root)?;
    let files: Vec<String> = walker(&root, &opts)?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| rel(&root, e.path()))
        .collect();
    Ok(json!({"ok": true, "files": files}))
}

fn guarded(f: impl FnOnce() -> Result<Value, String>) -> String {
    let v = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => json!({"ok": false, "error": e}),
        Err(_) => json!({"ok": false, "error": "internal error (panic) in crush-grep plugin"}),
    };
    v.to_string()
}

/// Store `s` in the thread-local buffer and write it (as a string or error
/// value) to `out`. Returns false if the buffer is unavailable.
unsafe fn put(out: *mut FfiValue, s: String, tag: FfiType) -> bool {
    let c = CString::new(s.replace('\0', "")).unwrap_or_default();
    RETURN_BUFFER
        .try_with(|b| {
            *b.borrow_mut() = c;
            let b = b.borrow();
            let string = FfiString {
                ptr: b.as_ptr(),
                len: b.as_bytes().len(),
            };
            // SAFETY: host guarantees `out` is valid for one write.
            unsafe {
                *out = FfiValue {
                    tag,
                    data: FfiValueData { string },
                };
            }
        })
        .is_ok()
}

/// Read `n` string arguments, or an error message.
unsafe fn string_args<'a>(
    args: *const FfiValue,
    count: usize,
    n: usize,
) -> Result<Vec<&'a str>, &'static str> {
    if count != n || (n > 0 && args.is_null()) {
        return Err("wrong argument count");
    }
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        // SAFETY: host passes `count` valid FfiValues; string data valid for the call.
        let a = unsafe { &*args.add(i) };
        if a.tag != FfiType::String {
            return Err("arguments must be strings");
        }
        let s = unsafe { a.data.string.as_str() }.ok_or("argument is not valid UTF-8")?;
        v.push(s);
    }
    Ok(v)
}

/// Shared export body: parse args, run `f` under catch_unwind, return JSON.
unsafe fn export(
    args: *const FfiValue,
    count: usize,
    out: *mut FfiValue,
    n: usize,
    f: impl FnOnce(&[&str]) -> Result<Value, String>,
) -> bool {
    match unsafe { string_args(args, count, n) } {
        Ok(a) => {
            let json = guarded(|| f(&a));
            unsafe { put(out, json, FfiType::String) }
        }
        Err(msg) => {
            unsafe { put(out, msg.to_string(), FfiType::Error) };
            false
        }
    }
}

unsafe extern "C" fn grep_impl(a: *const FfiValue, n: usize, out: *mut FfiValue) -> bool {
    unsafe { export(a, n, out, 3, |s| do_grep(s[0], s[1], s[2])) }
}

unsafe extern "C" fn walk_impl(a: *const FfiValue, n: usize, out: *mut FfiValue) -> bool {
    unsafe { export(a, n, out, 2, |s| do_walk(s[0], s[1])) }
}

unsafe extern "C" fn version_impl(a: *const FfiValue, n: usize, out: *mut FfiValue) -> bool {
    match unsafe { string_args(a, n, 0) } {
        Ok(_) => unsafe { put(out, VERSION.to_string(), FfiType::String) },
        Err(m) => {
            unsafe { put(out, m.to_string(), FfiType::Error) };
            false
        }
    }
}

static EXPORTS: &[CrushPluginExport] = &[
    CrushPluginExport {
        name: c"rust.grep".as_ptr(),
        func: grep_impl,
    },
    CrushPluginExport {
        name: c"rust.walk".as_ptr(),
        func: walk_impl,
    },
    CrushPluginExport {
        name: c"rust.grep_version".as_ptr(),
        func: version_impl,
    },
];

static PLUGIN: CrushPlugin = CrushPlugin {
    plugin_name: c"crush_grep".as_ptr(),
    exports: EXPORTS.as_ptr(),
    export_count: 3,
};

#[unsafe(no_mangle)]
pub extern "C" fn crush_plugin_init() -> *const CrushPlugin {
    &PLUGIN as *const CrushPlugin
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> String {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures").to_string()
    }

    // CRUSH_GREP_ROOT is process-global; all tests set the same value.
    fn base() {
        std::env::set_var("CRUSH_GREP_ROOT", fixture());
    }

    #[test]
    fn grep_finds_and_respects_gitignore() {
        base();
        let s = do_grep("needle", &fixture(), "{}").unwrap().to_string();
        assert!(s.contains("a.txt"), "{s}");
        assert!(!s.contains("ignored.log"), "{s}");
        assert!(!s.contains("skipme"), "{s}");
    }

    #[test]
    fn bad_regex_is_error_not_panic() {
        base();
        let out = guarded(|| do_grep("(", &fixture(), "{}"));
        assert!(out.contains("\"ok\":false"), "{out}");
    }

    #[test]
    fn outside_root_refused() {
        base();
        let out = guarded(|| do_walk("/", "{}"));
        assert!(out.contains("outside the allowed base"), "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        let tmp = std::env::temp_dir().join(format!("crush-grep-symlink-{}", std::process::id()));
        let inside = tmp.join("inside");
        let outside = tmp.join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "needle\n").unwrap();
        std::fs::write(inside.join("ok.txt"), "needle\n").unwrap();
        std::os::unix::fs::symlink(&outside, inside.join("dirlink")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), inside.join("filelink")).unwrap();
        let opts = parse_opts("{}").unwrap();
        let files: Vec<String> = walker(&inside, &opts)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .map(|e| rel(&inside, e.path()))
            .collect();
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(files, vec!["ok.txt".to_string()]);
    }

    #[test]
    fn opts_validation() {
        assert!(parse_opts("[1]").is_err());
        assert!(parse_opts("{\"max_matches\":-1}").is_err());
        assert_eq!(parse_opts("").unwrap().max_matches, DEFAULT_MAX_MATCHES);
    }
}
