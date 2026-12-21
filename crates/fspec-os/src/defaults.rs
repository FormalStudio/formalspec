//! macOS `defaults` keys, in the user's domains, with `current_host` in their per-host (ByHost)
//! domains, or with `system` in /Library/Preferences.
//!
//! Scalars are written with their type flag (`-bool`, `-int`, `-float`, `-string`). Arrays and
//! dicts use `-array` and `-dict` with every element given as an XML plist fragment, so element
//! types survive; the `defaults` command otherwise reads them all as strings.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Result, bail};
use fspec_core::Resource;
use fspec_core::apply::{Backend, Cx, Op, Phase, Records};
use fspec_core::facts::Os;
use fspec_core::journal::{Journal, Undo};
use fspec_core::resource::Defaults;
use fspec_core::runner::{Cmd, Runner};
use fspec_core::state::Entry;
use plist::{Value, XmlWriteOptions};
use serde_json::Map;

pub struct DefaultsBackend;

impl Backend for DefaultsBackend {
    fn name(&self) -> &'static str {
        "defaults"
    }

    fn handles(&self, cx: &Cx, r: &Resource) -> bool {
        cx.facts.os == Os::Darwin && matches!(r, Resource::Defaults(_))
    }

    fn phase(&self) -> Phase {
        Phase::Defaults
    }

    fn check(&self, _cx: &Cx, r: &Resource) -> Result<()> {
        let Resource::Defaults(d) = r else { return Ok(()) };
        if d.domain.is_empty() || d.domain.starts_with(['-', '/', '~', '.']) {
            bail!("defaults domain `{}` must be a bundle id or NSGlobalDomain", d.domain);
        }
        if d.key.is_empty() || d.key.starts_with('-') {
            bail!("defaults:{} {} has an invalid key", d.domain, d.key);
        }
        if d.system && d.current_host {
            bail!("defaults:{} {} cannot be both system and current_host", d.domain, d.key);
        }
        write_args(&to_plist(&d.value)?).map(drop)
    }

    fn drift(&self, cx: &Cx, entry: &Entry) -> Result<Vec<String>> {
        let Resource::Defaults(d) = &entry.resource else { return Ok(vec![]) };
        Ok(match read(cx.runner, d)? {
            Live::Unreadable => vec![],
            Live::Absent => vec!["key is missing".into()],
            Live::Value(v) if !same(d, &v, &to_plist(&d.value)?) => vec![format!("value is {}", brief(&v))],
            Live::Value(_) => vec![],
        })
    }

    fn commit(&self, cx: &Cx, ops: &[Op], _staging: &Path, journal: &mut Journal) -> Result<Records> {
        let mut records = Records::new();
        let mut touched = BTreeSet::new();
        for op in ops {
            let Resource::Defaults(d) = op.resource() else { unreachable!("defaults claims defaults") };
            let want = to_plist(&d.value)?;
            let live = read(cx.runner, d)?;
            if op.is_removal() {
                match live {
                    Live::Value(v) if same(d, &v, &want) => {
                        journal.record(Undo::Run { cmd: write(d, &v)? })?;
                        cx.runner.check(&delete(d))?;
                        touched.insert(d.target());
                    }
                    Live::Absent => {}
                    _ => println!("defaults:{} {} was changed outside fspec; left in place", d.domain, d.key),
                }
                continue;
            }
            if !matches!(&live, Live::Value(v) if same(d, v, &want)) {
                let undo = match &live {
                    Live::Value(old) => write(d, old)?,
                    _ => delete(d),
                };
                journal.record(Undo::Run { cmd: undo })?;
                cx.runner.check(&write(d, &want)?)?;
                touched.insert(d.target());
            }
            records.insert(op.key.clone(), Map::new());
        }
        // These processes hold their preferences in memory and write them back on their next save,
        // so a change only sticks once they restart. launchd relaunches them.
        let procs: BTreeSet<_> = touched.iter().filter_map(|domain| caching_process(domain)).collect();
        for proc in procs {
            cx.runner.run(&Cmd::new("killall").arg(proc))?;
        }
        Ok(records)
    }
}

/// Whether the live value already holds `want`. The Dock rewrites each tile it loads (a file://
/// URL, a bookmark, labels and dates), so its app lists match on the apps' paths, in order.
fn same(d: &Defaults, live: &Value, want: &Value) -> bool {
    let tiles = matches!(d.key.as_str(), "persistent-apps" | "persistent-others");
    if d.domain == "com.apple.dock" && tiles {
        return tile_paths(live).is_some() && tile_paths(live) == tile_paths(want);
    }
    live == want
}

fn tile_paths(v: &Value) -> Option<Vec<String>> {
    v.as_array()?
        .iter()
        .map(|tile| {
            let url = tile.as_dictionary()?.get("tile-data")?.as_dictionary()?.get("file-data")?.as_dictionary()?;
            let url = url.get("_CFURLString")?.as_string()?;
            let path = url.strip_prefix("file://").unwrap_or(url);
            Some(percent_decode(path.strip_suffix('/').unwrap_or(path)))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (b[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn caching_process(domain: &str) -> Option<&'static str> {
    match domain {
        "com.apple.dock" => Some("Dock"),
        "com.apple.finder" => Some("Finder"),
        "com.apple.systemuiserver" => Some("SystemUIServer"),
        _ => None,
    }
}

enum Live {
    /// The command printed nothing usable (a dry run, or no preferences for the domain yet).
    Unreadable,
    Absent,
    Value(Value),
}

fn read(runner: &dyn Runner, d: &Defaults) -> Result<Live> {
    let out = runner.run(&defaults(d).args(["export", &d.target(), "-"]))?;
    if out.status != 0 || out.stdout.trim().is_empty() {
        return Ok(Live::Unreadable);
    }
    let Some(dict) = Value::from_reader_xml(out.stdout.as_bytes())?.into_dictionary() else {
        return Ok(Live::Unreadable);
    };
    Ok(match dict.get(&d.key) {
        Some(v) => Live::Value(v.clone()),
        None => Live::Absent,
    })
}

/// `defaults`, with `-currentHost` before the verb for a per-host key.
fn defaults(d: &Defaults) -> Cmd {
    let cmd = Cmd::new("defaults");
    if d.current_host { cmd.arg("-currentHost") } else { cmd }
}

fn write(d: &Defaults, v: &Value) -> Result<Cmd> {
    Ok(defaults(d).args(["write", &d.target(), &d.key]).args(write_args(v)?))
}

fn delete(d: &Defaults) -> Cmd {
    defaults(d).args(["delete", &d.target(), &d.key])
}

fn to_plist(v: &serde_json::Value) -> Result<Value> {
    use serde_json::Value as J;
    Ok(match v {
        J::Null => bail!("a defaults value cannot be null; remove the line to delete the key"),
        J::Bool(b) => Value::Boolean(*b),
        J::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => Value::Integer(i.into()),
            (_, Some(u), _) => Value::Integer(u.into()),
            (_, _, Some(f)) => Value::Real(f),
            _ => bail!("number {n} cannot be written to defaults"),
        },
        J::String(s) => Value::String(s.clone()),
        J::Array(items) => Value::Array(items.iter().map(to_plist).collect::<Result<_>>()?),
        J::Object(map) => {
            Value::Dictionary(map.iter().map(|(k, v)| Ok((k.clone(), to_plist(v)?))).collect::<Result<_>>()?)
        }
    })
}

/// Everything after `defaults write <domain> <key>`.
fn write_args(v: &Value) -> Result<Vec<String>> {
    let s = |x: &str| x.to_string();
    Ok(match v {
        Value::Boolean(b) => vec![s("-bool"), b.to_string()],
        Value::Integer(i) => vec![s("-int"), i.to_string()],
        Value::Real(f) => vec![s("-float"), f.to_string()],
        Value::String(x) => vec![s("-string"), x.clone()],
        Value::Data(bytes) => vec![s("-data"), bytes.iter().map(|b| format!("{b:02x}")).collect()],
        Value::Array(items) => {
            let mut args = vec![s("-array")];
            for item in items {
                args.push(fragment(item)?);
            }
            args
        }
        Value::Dictionary(map) => {
            let mut args = vec![s("-dict")];
            for (k, item) in map {
                args.push(k.clone());
                args.push(fragment(item)?);
            }
            args
        }
        other => bail!("defaults cannot write {} values", brief(other)),
    })
}

/// One value as XML without the document wrapper, on a single line.
fn fragment(v: &Value) -> Result<String> {
    let mut buf = Vec::new();
    v.to_writer_xml_with_options(&mut buf, &XmlWriteOptions::default().root_element(false).indent(b' ', 0))?;
    Ok(String::from_utf8(buf)?.lines().map(str::trim).collect())
}

fn brief(v: &Value) -> String {
    match v {
        Value::Boolean(b) => b.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::String(s) => format!("{s:?}"),
        Value::Array(_) => "an array".into(),
        Value::Dictionary(_) => "a dict".into(),
        Value::Data(_) => "data".into(),
        Value::Date(_) => "a date".into(),
        _ => "an unsupported type".into(),
    }
}

#[cfg(test)]
mod tests;
