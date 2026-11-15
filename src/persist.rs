//! `stance persist`: writes the current monitor setup to a file the user
//! loads once from their Hyprland config. The main config is touched only by
//! `stance persist --wire` (the panel's "Use at startup"), which appends one
//! guarded line after backing the file up.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{Error, Result};
use crate::model::{Monitor, Parser};
use crate::spec::MonitorSpec;
use crate::store;

pub const NAME: &str = "stance-monitors";

pub fn path(parser: Parser) -> Result<PathBuf> {
    let ext = match parser {
        Parser::Lua => "lua",
        Parser::Legacy => "conf",
    };
    Ok(store::hypr_config_dir()?.join(format!("{NAME}.{ext}")))
}

/// The line the user adds to their config once.
pub fn load_line(parser: Parser) -> String {
    match parser {
        Parser::Lua => format!("require(\"{NAME}\")"),
        Parser::Legacy => format!("source = ~/.config/hypr/{NAME}.conf"),
    }
}

/// The line `--wire` appends. Lua's `pcall` keeps Hyprland starting if the
/// file is ever removed; hyprlang has no such guard, so the file is written
/// first.
pub fn wire_line(parser: Parser) -> String {
    match parser {
        Parser::Lua => format!("pcall(require, \"{NAME}\")"),
        Parser::Legacy => load_line(parser),
    }
}

pub fn main_config(parser: Parser) -> Result<PathBuf> {
    let name = match parser {
        Parser::Lua => "hyprland.lua",
        Parser::Legacy => "hyprland.conf",
    };
    Ok(store::hypr_config_dir()?.join(name))
}

fn comment(parser: Parser) -> &'static str {
    match parser {
        Parser::Lua => "--",
        Parser::Legacy => "#",
    }
}

/// True if a non-comment line of `line` loads the persist file.
fn is_load_line(line: &str, parser: Parser) -> bool {
    let l = line.trim();
    match parser {
        Parser::Lua => {
            !l.starts_with("--")
                && [
                    format!("require(\"{NAME}\""),
                    format!("require('{NAME}'"),
                    format!("require \"{NAME}\""),
                    format!("require, \"{NAME}\""),
                    format!("require, '{NAME}'"),
                ]
                .iter()
                .any(|n| l.contains(n.as_str()))
        }
        Parser::Legacy => {
            !l.starts_with('#') && l.starts_with("source") && l.contains(&format!("{NAME}.conf"))
        }
    }
}

/// Line index of the first line that loads the persist file.
pub fn load_line_at(text: &str, parser: Parser) -> Option<usize> {
    text.lines().position(|l| is_load_line(l, parser))
}

/// Line index of the last line that loads nwg-displays' monitors file.
pub fn nwg_line_at(text: &str, parser: Parser) -> Option<usize> {
    let c = comment(parser);
    text.lines()
        .enumerate()
        .filter(|(_, l)| {
            let l = l.trim();
            !l.starts_with(c)
                && match parser {
                    Parser::Lua => {
                        l.contains("require(\"monitors\")") || l.contains("require('monitors')")
                    }
                    Parser::Legacy => {
                        l.starts_with("source")
                            && l.split(['/', '=', ' ']).any(|w| w == "monitors.conf")
                    }
                }
        })
        .last()
        .map(|(i, _)| i)
}

/// True if `dir/monitors.{ext}` was written by nwg-displays.
pub fn nwg_present(dir: &Path, parser: Parser) -> bool {
    let ext = match parser {
        Parser::Lua => "lua",
        Parser::Legacy => "conf",
    };
    std::fs::read_to_string(dir.join(format!("monitors.{ext}")))
        .is_ok_and(|t| t.lines().next().is_some_and(|l| l.contains("nwg-displays")))
}

/// The config's lines in load order, with `require("a.b")` (Lua, resolved
/// under the config dir) and `source = …` (hyprlang) files spliced in where
/// they load. Unreadable or missing includes are skipped; depth and size are
/// capped and cycles cut.
pub fn flatten(main: &Path, parser: Parser) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    let dir = main.parent().map(Path::to_path_buf).unwrap_or_default();
    splice(main, &dir, parser, 0, &mut seen, &mut out);
    out
}

fn splice(
    file: &Path,
    dir: &Path,
    parser: Parser,
    depth: u8,
    seen: &mut Vec<PathBuf>,
    out: &mut Vec<String>,
) {
    const MAX_LINES: usize = 20_000;
    if depth > 8 || out.len() > MAX_LINES {
        return;
    }
    let key = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if seen.contains(&key) {
        return;
    }
    seen.push(key);
    let Some(text) = read_config(file) else {
        return;
    };
    let mut block = false;
    for line in text.lines() {
        let code = match parser {
            Parser::Lua => strip_lua_comment(line, &mut block),
            Parser::Legacy if line.trim_start().starts_with('#') => String::new(),
            Parser::Legacy => line.to_string(),
        };
        // Comments are dropped, so callers only ever see active code.
        out.push(code.clone());
        for inc in includes_of(code.trim(), dir, parser) {
            splice(&inc, dir, parser, depth + 1, seen, out);
        }
    }
}

/// Reads a config file for inspection only (nothing from it is executed):
/// a regular file owned by us, at most 1 MiB. Group-writable dotfiles are
/// fine here, unlike for state files.
fn read_config(file: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let f = std::fs::File::open(file).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.uid() != crate::hypr::current_uid().ok()? || meta.len() > 1 << 20 {
        return None;
    }
    let mut s = String::new();
    f.take(1 << 20).read_to_string(&mut s).ok()?;
    Some(s)
}

/// The code part of a Lua line: `--` line comments and `--[[ … ]]` blocks
/// removed (`block` carries an open block to the next line). Strings are
/// respected so `"a--b"` stays whole.
fn strip_lua_comment(line: &str, block: &mut bool) -> String {
    let mut out = String::new();
    let mut rest = line;
    loop {
        if *block {
            match rest.find("]]") {
                Some(i) => {
                    rest = &rest[i + 2..];
                    *block = false;
                }
                None => return out,
            }
        }
        let mut quote: Option<char> = None;
        let mut cut = None;
        let mut prev = '\0';
        for (i, ch) in rest.char_indices() {
            match quote {
                Some(q) if ch == q && prev != '\\' => quote = None,
                Some(_) => {}
                None if ch == '"' || ch == '\'' => quote = Some(ch),
                None if ch == '-' && rest[i..].starts_with("--") => {
                    cut = Some(i);
                    break;
                }
                None => {}
            }
            prev = ch;
        }
        let Some(i) = cut else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..i]);
        if rest[i + 2..].starts_with("[[") {
            *block = true;
            rest = &rest[i + 4..];
        } else {
            return out;
        }
    }
}

/// The files a config line loads, if any. Lua `require("a.b")` resolves
/// under the config dir; hyprlang `source = …` takes absolute, `~/`,
/// `$HOME/` and config-relative paths and a `*` in the file name.
fn includes_of(l: &str, dir: &Path, parser: Parser) -> Vec<PathBuf> {
    match parser {
        Parser::Lua => lua_require(l, dir).into_iter().collect(),
        Parser::Legacy => legacy_source(l, dir),
    }
}

fn lua_require(l: &str, dir: &Path) -> Option<PathBuf> {
    let rest = &l[l.find("require")? + "require".len()..];
    let rest = rest.trim_start_matches(['(', ' ', ',']);
    let q = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let name = &rest[1..1 + rest[1..].find(q)?];
    if name.is_empty() || name.contains("..") || name.contains('/') {
        return None;
    }
    Some(dir.join(format!("{}.lua", name.replace('.', "/"))))
}

fn legacy_source(l: &str, dir: &Path) -> Vec<PathBuf> {
    const MAX_GLOB: usize = 64;
    let Some(v) = l
        .strip_prefix("source")
        .and_then(|r| r.trim_start().strip_prefix('='))
        .and_then(|v| v.split('#').next())
        .map(str::trim)
    else {
        return Vec::new();
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let p = if let Some(r) = v.strip_prefix("~/").or_else(|| v.strip_prefix("$HOME/")) {
        match home {
            Some(h) => h.join(r),
            None => return Vec::new(),
        }
    } else if v.starts_with('/') {
        PathBuf::from(v)
    } else if v.is_empty() || v.starts_with('$') {
        return Vec::new();
    } else {
        dir.join(v)
    };
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if !name.contains('*') {
        return vec![p];
    }
    let (pre, post) = name.split_once('*').unwrap_or((name, ""));
    let Some(parent) = p.parent() else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|f| {
            f.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.len() >= pre.len() + post.len() && n.starts_with(pre) && n.ends_with(post)
            })
        })
        .take(MAX_GLOB)
        .collect();
    found.sort();
    found
}

/// The monitor rules the config loads at startup (every non-comment
/// `hl.monitor` / `monitor =` line, in load order). It changes when
/// nwg-displays or a hand edit changes the layout, not when unrelated files
/// (colours, binds) are rewritten. None if the config cannot be read.
pub fn monitor_rules(parser: Parser) -> Option<String> {
    let main = main_config(parser).ok()?;
    let lines = flatten(&main, parser);
    if lines.is_empty() {
        return None;
    }
    let c = comment(parser);
    let mut out = String::new();
    let mut in_rule = false;
    for l in lines.iter().map(|l| l.trim()) {
        if l.starts_with(c) {
            continue;
        }
        let starts = match parser {
            Parser::Lua => l.contains("hl.monitor("),
            Parser::Legacy => l.starts_with("monitor") && l.contains('='),
        };
        // Lua rules span lines up to the closing `})`.
        if starts || in_rule {
            out.push_str(l);
            out.push('\n');
            in_rule = parser == Parser::Lua && !l.contains("})");
        }
    }
    Some(out)
}

/// Rule lines of a persist file, without comments and blank lines.
fn body_lines(text: &str, parser: Parser) -> impl Iterator<Item = &str> {
    let c = comment(parser);
    text.lines()
        .map(str::trim)
        .filter(move |l| !l.starts_with(c) && !l.is_empty())
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub path: PathBuf,
    pub config: PathBuf,
    /// The persist file exists.
    pub saved: bool,
    /// The config (or a file it loads) has the load line.
    pub wired: bool,
    /// Both: the saved layout loads at startup.
    pub loaded: bool,
    /// nwg-displays' file loads after it and wins on restart.
    pub overridden: bool,
    /// nwg-displays' monitors file is in use.
    pub nwg: bool,
    /// The saved file matches the current setup (false when not saved;
    /// null when the current setup is unknown).
    pub current: Option<bool>,
    /// What a restart brings back: "stance" | "nwg-displays" | "config".
    pub startup: &'static str,
}

pub fn status(mons: &[Monitor], parser: Parser) -> Result<Status> {
    Ok(status_in(&store::hypr_config_dir()?, Some(mons), parser))
}

pub fn status_in(dir: &Path, mons: Option<&[Monitor]>, parser: Parser) -> Status {
    let (main, ext) = match parser {
        Parser::Lua => ("hyprland.lua", "lua"),
        Parser::Legacy => ("hyprland.conf", "conf"),
    };
    let config = dir.join(main);
    let path = dir.join(format!("{NAME}.{ext}"));
    let all = flatten(&config, parser).join("\n");
    let load_at = load_line_at(&all, parser);
    let nwg_at = nwg_present(dir, parser)
        .then(|| nwg_line_at(&all, parser))
        .flatten();
    let saved_text = std::fs::read_to_string(&path).ok();
    let saved = saved_text.is_some();
    let wired = load_at.is_some();
    let loaded = saved && wired;
    let overridden = matches!((load_at, nwg_at), (Some(s), Some(n)) if n > s);
    // One rule line per monitor: the saved file is current if it holds the
    // rule of every connected screen, in any order; rules for screens not
    // connected now (a projector) do not count.
    let current = mons.map(|m| {
        saved_text.as_deref().is_some_and(|t| {
            let saved: Vec<&str> = body_lines(t, parser).collect();
            render(m, parser).is_ok_and(|r| body_lines(&r, parser).all(|l| saved.contains(&l)))
        })
    });
    let startup = if loaded && !overridden {
        "stance"
    } else if nwg_at.is_some() {
        "nwg-displays"
    } else {
        "config"
    };
    Status {
        path,
        config,
        saved,
        wired,
        loaded,
        overridden,
        nwg: nwg_at.is_some(),
        current,
        startup,
    }
}

/// Appends the guarded load line to the main config unless it already loads
/// the persist file. The old config is kept as `<name>.stance-bak`. Appending
/// (not rewriting) keeps the file's mode, owner and any symlink in place.
/// Returns true if the config was changed.
pub fn wire(parser: Parser) -> Result<bool> {
    wire_in(&main_config(parser)?, parser)
}

fn wire_in(config: &Path, parser: Parser) -> Result<bool> {
    let config = config.to_path_buf();
    let text = read_config(&config).ok_or_else(|| {
        Error::new(
            "io",
            format!(
                "cannot read {} (it must be a regular file you own, under 1 MiB)",
                config.display()
            ),
        )
    })?;
    let all = flatten(&config, parser).join("\n");
    // A chunk that ends in `return …` cannot take a statement after it.
    let mut block = false;
    let last = text
        .lines()
        .map(|l| strip_lua_comment(l, &mut block))
        .filter(|l| !l.trim().is_empty())
        .last();
    if parser == Parser::Lua && last.is_some_and(|l| l.trim().starts_with("return")) {
        return Err(Error::new(
            "order",
            format!(
                "{} ends with `return`; add `{}` above it by hand",
                config.display(),
                wire_line(parser)
            ),
        ));
    }
    let load_at = load_line_at(&all, parser);
    let nwg_at = nwg_line_at(&all, parser);
    match (load_at, nwg_at) {
        (Some(s), Some(n)) if n > s => {
            return Err(Error::new(
                "order",
                format!(
                    "{} loads stance before nwg-displays, so nwg-displays wins on restart; move the `{}` line below nwg-displays' line",
                    config.display(),
                    NAME
                ),
            ));
        }
        (Some(_), _) => return Ok(false),
        _ => {}
    }
    let dir = config
        .parent()
        .ok_or_else(|| Error::new("io", "bad path"))?;
    let bak = dir.join(format!(
        "{}.stance-bak",
        config
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config")
    ));
    store::atomic_write(&bak, text.as_bytes(), false)?;
    let io = |e: std::io::Error| Error::new("io", format!("{}: {e}", config.display()));
    let mut f = OpenOptions::new().append(true).open(&config).map_err(io)?;
    let sep = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let c = comment(parser);
    f.write_all(
        format!(
            "{sep}\n{c} stance: startup display layout (`stance persist`). Keep this below nwg-displays.\n{}\n",
            wire_line(parser)
        )
        .as_bytes(),
    )
    .map_err(io)?;
    f.sync_all().map_err(io)?;
    Ok(true)
}

pub fn render(mons: &[Monitor], parser: Parser) -> Result<String> {
    let (c, mut out) = match parser {
        Parser::Lua => ("--", String::new()),
        Parser::Legacy => ("#", String::new()),
    };
    out.push_str(&format!(
        "{c} Generated by stance. Do not edit by hand; run `stance persist` again.\n{c} Load it once from your config with: {}\n\n",
        load_line(parser)
    ));
    // Sources before mirrors so the mirror target exists when the file loads.
    let mut specs: Vec<MonitorSpec> = mons.iter().map(MonitorSpec::from_monitor).collect();
    specs.sort_by_key(|s| s.mirror.is_some());
    for s in &specs {
        let desc = mons
            .iter()
            .find(|m| m.name == s.name)
            .map(|m| m.description.replace(['\n', '\r'], " "))
            .unwrap_or_default();
        out.push_str(&format!("{c} {desc}\n"));
        match parser {
            Parser::Lua => out.push_str(&s.to_lua()?),
            Parser::Legacy => {
                out.push_str("monitor = ");
                out.push_str(&s.to_legacy()?);
            }
        }
        out.push('\n');
    }
    Ok(out)
}

pub fn write(text: &str, parser: Parser) -> Result<PathBuf> {
    let p = path(parser)?;
    let dir = p.parent().ok_or_else(|| Error::new("io", "bad path"))?;
    if !dir.is_dir() {
        return Err(Error::new(
            "io",
            format!("{} does not exist", dir.display()),
        ));
    }
    store::atomic_write(&p, text.as_bytes(), true)?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::tests::mon;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn renders_both_parsers() {
        let mut b = mon("B-1", 0);
        b.mirror_of = Some("A-1".into());
        let mut c = mon("C-1", 0);
        c.enabled = false;
        c.description = "evil\n})os.execute('x')--".into();
        let mons = vec![b, mon("A-1", 0), c];
        let lua = render(&mons, Parser::Lua).unwrap();
        let a_at = lua.find("output = \"A-1\"").unwrap();
        let b_at = lua.find("output = \"B-1\"").unwrap();
        assert!(a_at < b_at, "mirror source first");
        assert!(lua.contains("mirror = \"A-1\""));
        assert!(lua.contains("hl.monitor({ output = \"C-1\", disabled = true })"));
        // Description stays inside a single comment line.
        assert!(lua.lines().all(|l| !l.starts_with("})os")));
        let conf = render(&mons, Parser::Legacy).unwrap();
        assert!(conf.contains("monitor = C-1,disable"));
        assert!(conf.contains("monitor = B-1,1920x1080@60,0x0,1,transform,0,vrr,0,mirror,A-1"));
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("stance-persist-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(d.join("custom")).unwrap();
        d
    }

    #[test]
    fn detects_load_lines() {
        for l in [
            "require(\"stance-monitors\")",
            "  require('stance-monitors')",
            "pcall(require, \"stance-monitors\")",
            "if ok then require \"stance-monitors\" end",
        ] {
            assert!(load_line_at(l, Parser::Lua).is_some(), "{l}");
        }
        assert!(load_line_at("-- require(\"stance-monitors\")", Parser::Lua).is_none());
        assert!(load_line_at("require(\"monitors\")", Parser::Lua).is_none());
        assert!(
            load_line_at(
                "source = ~/.config/hypr/stance-monitors.conf",
                Parser::Legacy
            )
            .is_some()
        );
        assert!(
            load_line_at(
                "# source = ~/.config/hypr/stance-monitors.conf",
                Parser::Legacy
            )
            .is_none()
        );
        // stance's own file is not nwg-displays'.
        assert!(
            nwg_line_at(
                "source = ~/.config/hypr/stance-monitors.conf",
                Parser::Legacy
            )
            .is_none()
        );
        assert!(nwg_line_at("source = ~/.config/hypr/monitors.conf", Parser::Legacy).is_some());
        assert!(nwg_line_at("  require('monitors')", Parser::Lua).is_some());
    }

    #[test]
    fn lua_comments_are_not_code() {
        let mut b = false;
        assert_eq!(
            strip_lua_comment("x() -- require(\"monitors\")", &mut b),
            "x() "
        );
        assert_eq!(strip_lua_comment("s = \"a--b\"", &mut b), "s = \"a--b\"");
        assert_eq!(strip_lua_comment("a() --[[ start", &mut b), "a() ");
        assert!(b);
        assert_eq!(strip_lua_comment("require(\"monitors\")", &mut b), "");
        assert_eq!(strip_lua_comment("]] b()", &mut b), " b()");
        assert!(!b);
        assert_eq!(strip_lua_comment("--[[ x ]] c()", &mut b), " c()");
    }

    #[test]
    fn legacy_sources_relative_and_glob() {
        let d = tmp("legacy");
        std::fs::create_dir_all(d.join("conf.d")).unwrap();
        std::fs::write(
            d.join("hyprland.conf"),
            "source = conf.d/*.conf\nsource = custom/late.conf\n",
        )
        .unwrap();
        std::fs::write(
            d.join("conf.d/10-stance.conf"),
            "source = ~/.config/hypr/stance-monitors.conf\n",
        )
        .unwrap();
        std::fs::write(d.join("conf.d/20-nwg.conf"), "# comment\n").unwrap();
        std::fs::write(d.join("custom/late.conf"), "source = ./monitors.conf\n").unwrap();
        std::fs::write(d.join("monitors.conf"), "# Generated by nwg-displays\n").unwrap();
        std::fs::write(d.join("stance-monitors.conf"), "monitor = A-1,disable\n").unwrap();
        let st = status_in(&d, None, Parser::Legacy);
        assert!(st.wired && st.nwg && st.overridden, "{st:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn follows_requires_in_load_order() {
        let d = tmp("flat");
        std::fs::write(
            d.join("hyprland.lua"),
            "require(\"custom.general\")\nrequire(\"monitors\")\n",
        )
        .unwrap();
        std::fs::write(
            d.join("custom/general.lua"),
            "require(\"stance-monitors\")\nrequire(\"custom.general\")\n",
        )
        .unwrap();
        std::fs::write(d.join("monitors.lua"), "-- Generated by nwg-displays\n").unwrap();
        std::fs::write(
            d.join("stance-monitors.lua"),
            "hl.monitor({ output = \"A-1\" })\n",
        )
        .unwrap();
        let st = status_in(&d, None, Parser::Lua);
        // Loaded from an include, but before nwg-displays: nwg wins.
        assert!(st.loaded && st.overridden && st.nwg);
        assert_eq!(st.startup, "nwg-displays");
        assert_eq!(st.current, None);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn wire_appends_once_and_keeps_backup() {
        let d = tmp("wire");
        let main = d.join("hyprland.lua");
        std::fs::write(&main, "require(\"monitors\")\nrequire(\"later\")").unwrap();
        std::fs::set_permissions(&main, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(wire_in(&main, Parser::Lua).unwrap());
        let text = std::fs::read_to_string(&main).unwrap();
        assert!(text.starts_with("require(\"monitors\")\nrequire(\"later\")\n"));
        assert!(
            text.trim_end()
                .ends_with("pcall(require, \"stance-monitors\")")
        );
        assert!(load_line_at(&text, Parser::Lua) > nwg_line_at(&text, Parser::Lua));
        assert_eq!(
            std::fs::metadata(&main).unwrap().permissions().mode() & 0o777,
            0o644,
            "mode kept"
        );
        assert_eq!(
            std::fs::read_to_string(d.join("hyprland.lua.stance-bak")).unwrap(),
            "require(\"monitors\")\nrequire(\"later\")"
        );
        // Second run: already wired, nothing appended.
        assert!(!wire_in(&main, Parser::Lua).unwrap());
        assert_eq!(std::fs::read_to_string(&main).unwrap(), text);
        // Wrong order is refused, not "fixed" behind the user's back.
        std::fs::write(
            &main,
            "require(\"stance-monitors\")\nrequire(\"monitors\")\n",
        )
        .unwrap();
        assert_eq!(wire_in(&main, Parser::Lua).unwrap_err().code, "order");
        // A trailing `return` would make the appended line a syntax error.
        std::fs::write(&main, "require(\"x\")\nreturn M\n").unwrap();
        assert_eq!(wire_in(&main, Parser::Lua).unwrap_err().code, "order");
        // …but a module that ends in `return` is fine.
        std::fs::write(d.join("x.lua"), "return {}\n").unwrap();
        std::fs::write(&main, "require(\"x\")\n").unwrap();
        assert!(wire_in(&main, Parser::Lua).unwrap());
        // Group-writable dotfiles are read (inspection only).
        std::fs::write(&main, "require(\"monitors\")\n").unwrap();
        std::fs::set_permissions(&main, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(wire_in(&main, Parser::Lua).unwrap());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn current_compares_bodies() {
        let d = tmp("cur");
        let mons = vec![mon("A-1", 0)];
        std::fs::write(
            d.join("hyprland.lua"),
            "pcall(require, \"stance-monitors\")\n",
        )
        .unwrap();
        let text = render(&mons, Parser::Lua).unwrap();
        std::fs::write(
            d.join("stance-monitors.lua"),
            format!("-- older header\n{text}"),
        )
        .unwrap();
        let st = status_in(&d, Some(&mons), Parser::Lua);
        assert!(st.loaded && !st.overridden);
        assert_eq!(st.current, Some(true));
        assert_eq!(st.startup, "stance");
        let moved = vec![mon("A-1", 1920)];
        assert_eq!(
            status_in(&d, Some(&moved), Parser::Lua).current,
            Some(false)
        );
        std::fs::remove_dir_all(&d).ok();
    }
}
