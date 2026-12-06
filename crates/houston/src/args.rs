//! A small, strict argument checker for the CLI verbs.
//!
//! The verbs used to look their flags up with `args.iter().any(..)` and
//! `position(flag) + get(i + 1)`. That silently ignored anything it did not
//! know (`provision --minimall` applied the preset), let a value-taking flag
//! with no value fall through (`--keep`, `--tail`), and took the next flag as a
//! value (`keygen --help` created a directory called `--help`). This checks
//! every argument against the verb's declared flags BEFORE the verb does
//! anything, and fails with the usage line otherwise.
//!
//! Deliberately tiny: no derive, no subcommand tree, no completions. The real
//! parser comes with the split of cli.rs.

use std::fmt;

/// End the process with this code, printing nothing more. Used for `--help`
/// (0) and for verbs whose exit code carries an answer (`doctor` → 1 when it
/// found problems, `update --check` → [`UPDATE_AVAILABLE`]).
#[derive(Debug)]
pub struct Exit(pub u8);

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "exit {}", self.0)
    }
}
impl std::error::Error for Exit {}

/// The command line itself is wrong: printed as `houston: <msg>`, exit 2.
#[derive(Debug)]
pub struct UsageError(pub String);

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for UsageError {}

/// Exit code of a usage error.
pub const USAGE: u8 = 2;
/// Exit code of `houston update --check` when a newer release exists, so a
/// script can tell "up to date" (0) from "update available" from "could not
/// check" (1). 100 is what `dnf check-update` uses for the same answer.
pub const UPDATE_AVAILABLE: u8 = 100;

pub fn usage_error(msg: impl Into<String>) -> anyhow::Error {
    UsageError(msg.into()).into()
}

/// What a verb accepts. Each entry of `switches`/`options` is one flag with
/// its aliases, canonical name first.
pub struct Spec {
    /// Shown on `--help` and after every error, e.g. `houston doctor [--fix]`.
    pub usage: &'static str,
    /// Flags that take no value.
    pub switches: &'static [&'static [&'static str]],
    /// Flags that take exactly one value (`--tag v2` or `--tag=v2`).
    pub options: &'static [&'static [&'static str]],
    /// How many positional arguments are allowed, at least and at most.
    pub positional: (usize, usize),
}

/// The checked arguments.
#[derive(Debug, Default)]
pub struct Args {
    positional: Vec<String>,
    switches: Vec<&'static str>,
    options: Vec<(&'static str, String)>,
}

impl Args {
    /// Whether a switch was given; `name` is its canonical (first) alias.
    pub fn flag(&self, name: &str) -> bool {
        self.switches.contains(&name)
    }

    /// An option's value (the last one, if repeated).
    pub fn value(&self, name: &str) -> Option<&str> {
        self.options.iter().rev().find(|(n, _)| *n == name).map(|(_, v)| v.as_str())
    }

    pub fn positional(&self) -> &[String] {
        &self.positional
    }
}

fn canonical(table: &'static [&'static [&'static str]], a: &str) -> Option<&'static str> {
    table.iter().find(|aliases| aliases.contains(&a)).map(|aliases| aliases[0])
}

fn is_help(a: &str) -> bool {
    a == "--help" || a == "-h"
}

/// Check `args` against `spec`. `--help`/`-h` anywhere before `--` prints the
/// usage and ends with exit 0 — it is never taken as a value or a name.
pub fn parse(args: &[String], spec: &Spec) -> anyhow::Result<Args> {
    let fail = |msg: String| usage_error(format!("{msg}\nusage: {}", spec.usage));
    if args.iter().take_while(|a| *a != "--").any(|a| is_help(a)) {
        println!("usage: {}", spec.usage);
        return Err(Exit(0).into());
    }
    let mut out = Args::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            out.positional.extend(it.by_ref().cloned());
            break;
        }
        // A lone "-" is a conventional positional (stdin); anything else
        // starting with '-' is a flag and must be one this verb knows.
        if !a.starts_with('-') || a == "-" {
            out.positional.push(a.clone());
            continue;
        }
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        if let Some(s) = canonical(spec.switches, name) {
            if inline.is_some() {
                return Err(fail(format!("{name} takes no value")));
            }
            out.switches.push(s);
        } else if let Some(o) = canonical(spec.options, name) {
            let v = match inline {
                Some(v) => v,
                None => match it.next() {
                    Some(v) if !v.starts_with('-') || v == "-" => v.clone(),
                    Some(v) => return Err(fail(format!("{name} needs a value, but got the flag {v:?}"))),
                    None => return Err(fail(format!("{name} needs a value"))),
                },
            };
            if v.is_empty() {
                return Err(fail(format!("{name} needs a value")));
            }
            out.options.push((o, v));
        } else {
            return Err(fail(format!("unknown flag {name:?}")));
        }
    }
    let (min, max) = spec.positional;
    if out.positional.len() > max {
        return Err(fail(format!("unexpected argument {:?}", out.positional[max])));
    }
    if out.positional.len() < min {
        return Err(fail("missing argument".to_string()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: Spec = Spec {
        usage: "houston thing <file> [--tag <t>] [--json]",
        switches: &[&["--json"], &["--yes", "-y"]],
        options: &[&["--tag"], &["--tail", "-n"]],
        positional: (1, 1),
    };

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    fn usage_msg(r: anyhow::Result<Args>) -> String {
        let e = r.expect_err("must be rejected");
        e.downcast_ref::<UsageError>().map(|u| u.0.clone()).unwrap_or_else(|| panic!("not a usage error: {e}"))
    }

    #[test]
    fn known_flags_values_and_aliases() {
        let a = parse(&v(&["f.txt", "--tag", "v2", "-y", "-n", "5"]), &SPEC).unwrap();
        assert_eq!(a.positional(), ["f.txt"]);
        assert_eq!(a.value("--tag"), Some("v2"));
        assert_eq!(a.value("--tail"), Some("5"), "an alias answers to the canonical name");
        assert!(a.flag("--yes") && !a.flag("--json"));
        let a = parse(&v(&["--tag=v3", "f.txt"]), &SPEC).unwrap();
        assert_eq!(a.value("--tag"), Some("v3"));
    }

    #[test]
    fn unknown_flags_are_errors_not_ignored() {
        assert!(usage_msg(parse(&v(&["f.txt", "--jsno"]), &SPEC)).contains("unknown flag \"--jsno\""));
        // The message carries the usage line, so the fix is on screen.
        assert!(usage_msg(parse(&v(&["f.txt", "-x"]), &SPEC)).contains("usage: houston thing"));
    }

    #[test]
    fn a_missing_value_is_an_error() {
        assert!(usage_msg(parse(&v(&["f.txt", "--tag"]), &SPEC)).contains("--tag needs a value"));
        assert!(usage_msg(parse(&v(&["f.txt", "--tag="]), &SPEC)).contains("--tag needs a value"));
        // The next flag is not a value, and eating it would lose it.
        assert!(usage_msg(parse(&v(&["f.txt", "--tail", "--json"]), &SPEC)).contains("got the flag \"--json\""));
    }

    #[test]
    fn help_is_never_a_value_or_a_name() {
        for args in [&["--help"][..], &["f.txt", "-h"], &["--tag", "--help"]] {
            let e = parse(&v(args), &SPEC).expect_err("help ends the verb");
            assert_eq!(e.downcast_ref::<Exit>().map(|e| e.0), Some(0), "{args:?}");
        }
        // After `--` it is just text.
        let a = parse(&v(&["--", "--help"]), &SPEC).unwrap();
        assert_eq!(a.positional(), ["--help"]);
    }

    #[test]
    fn positional_counts_are_enforced() {
        assert!(usage_msg(parse(&v(&[]), &SPEC)).contains("missing argument"));
        assert!(usage_msg(parse(&v(&["a", "b"]), &SPEC)).contains("unexpected argument \"b\""));
        assert!(usage_msg(parse(&v(&["a", "--json=1"]), &SPEC)).contains("takes no value"));
    }
}
