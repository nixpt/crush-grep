# crush-grep

A proof of concept: a Crush library backed by a **Rust native plugin** that wraps
ripgrep's library crates (`grep-regex`, `grep-searcher`, `ignore`). It shows
that Crush can use real Rust crates through the host-approved plugin path
(`crush-pkg run --rust-plugin ... --plugin-export ...`).

```
plugin/        Rust cdylib `crush-grep-plugin` (exports rust.grep, rust.walk, rust.grep_version)
src/grep.crush Crush library: grep(pattern, root, opts), walk(root, opts), version()
examples/cli/  tiny rg-like CLI printing path:line:text
tests/         Crush test package + fixture tree; run-tests.sh drives everything
```

## Build and run

Needs a Rust toolchain and a `crush-pkg` host built from
[crush-ast](https://github.com/nixpt/crush-ast) 0.13.x. The plugin pins
`crush-ffi = "=0.13.0"`, and the host and the plugin must agree on that ABI.

```sh
cargo build --release --manifest-path plugin/Cargo.toml --target-dir target
LIB=$PWD/target/release/libcrush_grep_plugin.so      # absolute path required

cd examples/cli
CRUSH_GREP_ROOT=/path/to/search crush-pkg run \
  --rust-plugin "$LIB" \
  --plugin-export rust.grep --plugin-export rust.walk --plugin-export rust.grep_version \
  -- 'fn main' /path/to/search            # also: -i, -g GLOB (repeatable)
```

CI (`.github/workflows/ci.yml`) installs the Crush 0.13.0 release with
[setup-crush](https://github.com/nixpt/setup-crush) and runs the same script.

`bash run-tests.sh` builds the plugin, runs `cargo test` and
`cargo clippy -- -D warnings`, runs the Crush tests against `tests/fixtures`,
checks that an ungranted export fails with `unknown capability`, runs the CLI
and `crush-pkg check`. It uses `crush-pkg` from `PATH` (override with
`CRUSH_PKG`).

Use from Crush (depend on this package, `[[dependencies]] name = "grep"`):

```crush
import grep { grep, walk }

let res = grep("fn main", "src", {"ignore_case": true, "glob": ["*.rs"], "max_matches": 50})
for m in res["matches"] { print(m["path"] + ":" + conv.to_str(m["line"]) + ":" + m["text"]) }
```

`opts` keys (all optional): `glob` (array of gitignore-style globs, whitelist),
`ignore_case`, `hidden` (include dotfiles), `max_matches` (default 1000).
Paths are returned relative to `root`. `grep` returns
`{ok, matches:[{path,line,text}], files_searched, truncated}`; `walk` returns
`{ok, files}`. The library throws on `ok:false`; a bad regex is an error, never
a panic. The walk honours `.gitignore`/`.ignore` (no git repo required),
skips hidden files unless asked, does not follow symlinks, and skips binary
files.

## Security note

The plugin is **trusted native code running in the host process**. The host
chooses the library and each export; `capsule.toml` cannot. Native code
**bypasses Crush's grants**, including `--fs` / `--fs-root`: the plugin reads
files with the process's own permissions, no `--fs` needed.

The one boundary this plugin enforces itself: every export canonicalizes
`root` and refuses it (`ok:false`, Crush throws) unless it lies inside the
allowed base, which is env `CRUSH_GREP_ROOT` (canonicalized) or, when unset,
the process cwd. Symlinks are never followed, so a link inside the tree cannot
lead out of it. Set `CRUSH_GREP_ROOT` deliberately; it is the only sandbox.
Panics are caught at the FFI boundary and turned into `ok:false`.

## FFI limits

The plugin ABI (`crush-ffi` 0.12.0) passes only null, bool, int, float and
string; arrays and objects are rejected. So `opts` goes in as a JSON string
and results come back as a JSON string that `grep.crush` decodes with
`json.parse`. Returned strings live in a plugin-owned thread-local buffer
valid until the next call on that thread. `crush-ffi` is a path dependency
because the host is 0.12.0 and crates.io has a newer ABI.

## Not a normal registry capsule (yet)

A registry capsule cannot ship or select native code; the user has to build
the `.so` and pass `--rust-plugin`/`--plugin-export` to the host themselves.
Until the host can install trusted plugins, crush-grep is source-only.

## License

MIT OR Apache-2.0.
