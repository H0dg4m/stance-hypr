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
    let Ok(text) = store::read_checked(file) else {
        return;
    };
    let c = comment(parser);
    for line in text.lines() {
        out.push(line.to_string());
        let l = line.trim();
        if l.starts_with(c) {
            continue;
        }
        if let Some(inc) = include_of(l, dir, parser) {
            splice(&inc, dir, parser, depth + 1, seen, out);
        }
    }
}

/// The file a config line loads, if any.
fn include_of(l: &str, dir: &Path, parser: Parser) -> Option<PathBuf> {
    match parser {
        Parser::Lua => {
            let rest = &l[l.find("require")? + "require".len()..];
            let rest = rest.trim_start_matches(['(', ' ', ',']);
            let q = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
            let name = &rest[1..1 + rest[1..].find(q)?];
            if name.is_empty() || name.contains("..") || name.contains('/') {
                return None;
            }
            Some(dir.join(format!("{}.lua", name.replace('.', "/"))))
        }
        Parser::Legacy => {
            let v = l
                .strip_prefix("source")?
                .trim_start()
                .strip_prefix('=')?
                .trim();
            let v = v.split('#').next()?.trim();
            let p = match v.strip_prefix("~/") {
                Some(r) => PathBuf::from(std::env::var_os("HOME")?).join(r),
                None => PathBuf::from(v),
            };
            p.is_absolute().then_some(p)
        }
    }
}

/// Body of a persist file without its header comments, for comparing a
/// saved file with what the current setup would produce.
fn body(text: &str, parser: Parser) -> String {
    let c = comment(parser);
    text.lines()
        .filter(|l| !l.trim_start().starts_with(c) && !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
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
    let current = mons.map(|m| {
        saved_text
            .as_deref()
            .is_some_and(|t| render(m, parser).is_ok_and(|r| body(t, parser) == body(&r, parser)))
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
    let text = store::read_checked(&config)?;
    let all = flatten(&config, parser).join("\n");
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
