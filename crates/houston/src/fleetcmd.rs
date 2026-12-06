//! `houston mcp` and `houston plugin` — configuration applied across EVERY
//! account. Add-operations are passthrough-then-propagate: the real `claude`
//! CLI runs ONCE against a source account (full flag parity, real validation
//! and downloads), then the resulting config diff is copied into every other
//! account. See houston_core::fleet.

use anyhow::{anyhow, Context};
use houston_core::accounts::{self, Account};
use houston_core::fleet::{self, AddOutcome, Obj, Sub};

/// The accounts to apply to. At least one is required — the source account is
/// the one the real `claude` runs against.
fn load_fleet() -> anyhow::Result<Vec<Account>> {
    let accs = accounts::load().unwrap_or_default();
    if accs.is_empty() {
        return Err(anyhow!("no accounts registered — add one with: houston accounts add <label>"));
    }
    Ok(accs)
}

/// A per-account presence table, the v1 layout: one row per config key, one
/// column per account.
///
/// Cells are rendered ONCE up front and each column is sized to what it actually
/// holds. A fixed width worked while every cell was "on"/"off"/"—", and broke the
/// moment `policy` put a settings value in one: the table reserved 12 columns for
/// a 28-character value and every row after it was ragged.
fn print_table(header: &str, rows: &[String], accs: &[Account], cell: impl Fn(&str, usize) -> String) {
    let cells: Vec<Vec<String>> = rows.iter().map(|r| (0..accs.len()).map(|i| cell(r, i)).collect()).collect();
    let w = rows.iter().map(|r| r.chars().count()).max().unwrap_or(0).max(header.len());
    let col: Vec<usize> = accs
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let widest = cells.iter().map(|row| row[i].chars().count()).max().unwrap_or(0);
            widest.max(a.id.chars().count()).max(3)
        })
        .collect();
    print!("{header:<w$}");
    for (i, a) in accs.iter().enumerate() {
        print!("  {:<width$}", a.id, width = col[i]);
    }
    println!();
    for (r, row) in rows.iter().zip(&cells) {
        print!("{r:<w$}");
        for (i, c) in row.iter().enumerate() {
            print!("  {:<width$}", c, width = col[i]);
        }
        println!();
    }
}

// ------------------------------------------------------------------ policy --

/// ```text
/// houston policy [ls]                        drift table across accounts
/// houston policy get <key>                   the value in each account
/// houston policy sync <key|--all> --from <id> [--apply]
/// ```
///
/// Dry run by default. These keys decide what Claude does *without asking* —
/// `permissions` most of all — so nothing is written until `--apply` says so.
pub fn policy(args: &[String]) -> anyhow::Result<()> {
    use houston_core::policy;
    let accs = load_fleet()?;
    match args.first().map(String::as_str) {
        Some("get") => {
            let key = args.get(1).ok_or_else(|| anyhow!("usage: houston policy get <key>"))?;
            if !policy::is_known(key) {
                return Err(unknown_key(key));
            }
            for a in &accs {
                match policy::get(a, key) {
                    Some(v) => println!("account-{}:\n{}", a.id, serde_json::to_string_pretty(&v)?),
                    None => println!("account-{}: (unset)", a.id),
                }
            }
            Ok(())
        }
        Some("sync") => {
            let key = sync_key(&args[1..]);
            let all = args.iter().any(|a| a == "--all");
            let apply = args.iter().any(|a| a == "--apply");
            let from = args
                .iter()
                .position(|a| a == "--from")
                .and_then(|i| args.get(i + 1))
                .ok_or_else(|| anyhow!("say which account is the source: --from <id>"))?;
            let source = accs
                .iter()
                .find(|a| &a.id == from)
                .ok_or_else(|| anyhow!("no such account: {from}"))?
                .clone();
            let keys: Vec<&str> = match (&key, all) {
                (Some(k), _) if policy::is_known(k) => vec![k.as_str()],
                (Some(k), _) => return Err(unknown_key(k)),
                (None, true) => policy::KEYS.iter().map(|k| k.name).collect(),
                (None, false) => return Err(anyhow!("name a key, or --all (try: houston policy ls)")),
            };

            let mut any = false;
            for key in keys {
                // The plan is printed either way: with --apply it is the record of
                // what happened, without it the proposal.
                let rows = if apply {
                    policy::sync(&accs, &source, key)
                } else {
                    policy::plan_checked(&accs, &source, key)
                };
                for (id, res) in rows {
                    match res {
                        Ok(policy::Change::Same) => {}
                        Ok(policy::Change::SourceUnset) => {}
                        Ok(policy::Change::Add) => {
                            any = true;
                            println!("{} {key} → account-{id} (was unset)", mark(apply));
                        }
                        Ok(policy::Change::Replace(old)) => {
                            any = true;
                            println!("{} {key} → account-{id} (replaces {old})", mark(apply));
                        }
                        Err(e) => {
                            any = true;
                            println!("! {key} account-{id}: {e}");
                        }
                    }
                }
            }
            if !any {
                println!("every account already matches account-{}", source.id);
            } else if !apply {
                println!("\nnothing was written. Add --apply to do it.");
            }
            Ok(())
        }
        None | Some("ls") | Some("list") | Some("diff") => {
            let names: Vec<String> = policy::KEYS.iter().map(|k| k.name.to_string()).collect();
            let vals: Vec<Vec<Option<serde_json::Value>>> =
                policy::KEYS.iter().map(|k| accs.iter().map(|a| policy::get(a, k.name)).collect()).collect();
            print_table("SETTING", &names, &accs, |name, i| {
                let row = policy::KEYS.iter().position(|k| k.name == name).unwrap_or(0);
                policy::summarize(vals[row][i].as_ref())
            });
            // Naming the drifted keys is the point of the table; a wall of values
            // where two cells differ by one character is not readable on its own.
            let drift: Vec<&str> =
                policy::KEYS.iter().map(|k| k.name).filter(|k| !policy::agrees(&accs, k)).collect();
            if drift.is_empty() {
                println!("\nevery account agrees on all {} keys.", policy::KEYS.len());
            } else {
                println!("\ndrifted: {}", drift.join(", "));
                println!("to make them match:  houston policy sync {} --from <account>", drift[0]);
            }
            println!("\nHouston writes each account's USER scope only — the one scope that means");
            println!("the same thing everywhere. Project and local settings are left alone.");
            Ok(())
        }
        Some(other) => Err(anyhow!("unknown policy subcommand: {other} (ls | get | sync)")),
    }
}

/// The key named in `policy sync …`: the first positional argument, wherever it
/// sits. It used to be "the argument right after `sync`", so the equally natural
/// `policy sync --from work permissions` read `--from` as the key slot, found a
/// flag there, and failed with "name a key".
fn sync_key(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--from" {
            i += 2; // the flag and its value
            continue;
        }
        if !a.starts_with("--") {
            return Some(a.clone());
        }
        i += 1;
    }
    None
}

fn mark(applied: bool) -> &'static str {
    if applied { "+" } else { "would set" }
}

fn unknown_key(key: &str) -> anyhow::Error {
    let known: Vec<&str> = houston_core::policy::KEYS.iter().map(|k| k.name).collect();
    anyhow!(
        "Houston does not propagate {key:?}.\nIt owns: {}\n\
         (statusLine, hooks, enabledPlugins, mcpServers and cleanupPeriodDays have their own commands.)",
        known.join(", ")
    )
}

// --------------------------------------------------------------------- mcp --

/// The arguments that belong to `claude mcp add` itself: everything before a
/// `--`. What follows is the server's OWN command line, where `-s project` is
/// an argument to the server and says nothing about Houston's scope.
fn own_args(args: &[String]) -> &[String] {
    match args.iter().position(|a| a == "--") {
        Some(i) => &args[..i],
        None => args,
    }
}

/// Whether the arguments ask `claude mcp add` for a scope other than `user`
/// (`-s X`, `--scope X`, `--scope=X`), looking only before `--`.
fn asks_for_non_user_scope(args: &[String]) -> bool {
    let own = own_args(args);
    own.iter().enumerate().any(|(i, a)| {
        if a == "-s" || a == "--scope" {
            own.get(i + 1).map(String::as_str) != Some("user")
        } else if let Some(v) = a.strip_prefix("--scope=").or_else(|| a.strip_prefix("-s=")) {
            v != "user"
        } else {
            false
        }
    })
}

/// Read every account's map strictly, naming the account that failed.
fn read_all(accs: &[Account], sub: Sub) -> anyhow::Result<Vec<Obj>> {
    accs.iter()
        .map(|a| fleet::read_sub(a, sub).with_context(|| format!("account-{}: reading its {}s", a.id, sub.noun())))
        .collect()
}

/// Print what an add-style operation did, removals included, and fail if any
/// account could not be updated.
fn report_add(sub: Sub, accs: &[Account], out: &AddOutcome, rm_hint: &str) -> anyhow::Result<()> {
    let src = &accs[0].id;
    for k in &out.vanished {
        println!(
            "! {} {k:?} disappeared from account-{src} while claude ran. It was NOT removed from the other \
             accounts; to remove it everywhere on purpose: {rm_hint} {k}",
            sub.noun()
        );
    }
    if out.changed.is_empty() {
        println!("houston: claude made no change in account-{src}; nothing to propagate");
        return Ok(());
    }
    let updated = out.results.iter().filter(|(_, r)| matches!(r, Ok(true))).count();
    let failed: Vec<(&String, &std::io::Error)> =
        out.results.iter().filter_map(|(id, r)| r.as_ref().err().map(|e| (id, e))).collect();
    let present = accs.len() - failed.len();
    for k in fleet::keys(std::slice::from_ref(&out.changed)) {
        let scope = if failed.is_empty() {
            format!("all {} accounts", accs.len())
        } else {
            format!("{present} of {} accounts", accs.len())
        };
        println!("✓ {} {k:?} in {scope} (copied to {updated} that differed)", sub.noun());
    }
    for (id, e) in &failed {
        println!("! account-{id}: not updated: {e}");
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(anyhow!("{} account(s) could not be updated", failed.len()))
    }
}

/// Apply one patch to every account and print an honest summary: which
/// accounts actually changed, not "all N" regardless.
fn patch_everywhere(accs: &[Account], sub: Sub, set: &Obj, remove: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut changed, mut failed) = (Vec::new(), Vec::new());
    for a in accs {
        match fleet::patch_sub(a, sub, set, remove) {
            Ok(true) => changed.push(format!("account-{}", a.id)),
            Ok(false) => {}
            Err(e) => {
                println!("! account-{}: {e}", a.id);
                failed.push(a.id.clone());
            }
        }
    }
    (changed, failed)
}

/// ```text
/// houston mcp add <name> [claude mcp add flags/args...]
/// houston mcp add-json <name> '<json>'
/// houston mcp rm <name>
/// houston mcp ls
/// ```
pub fn mcp(args: &[String]) -> anyhow::Result<()> {
    let accs = load_fleet()?;
    match args.first().map(String::as_str) {
        Some(sub @ ("add" | "add-json")) => {
            // Only the USER scope propagates: local/project scopes are
            // per-directory and mean nothing in another account.
            if asks_for_non_user_scope(&args[1..]) {
                return Err(anyhow!(
                    "only user-scope servers propagate across accounts; for local/project scope use claude directly"
                ));
            }
            // The documented form puts the name first. When the source already
            // has it, `claude mcp add` refuses (or changes nothing) — and the
            // accounts that LACK it would never get it. So the run is skipped
            // and the existing definition is what propagates.
            let name = args.get(1).filter(|a| !a.starts_with('-')).cloned();
            let already = match &name {
                Some(n) => fleet::mcp_servers(&accs[0])
                    .with_context(|| format!("account-{}: reading its mcp servers; nothing was changed", accs[0].id))?
                    .contains_key(n),
                None => false,
            };
            let mut claude_args: Vec<String> = vec!["mcp".into(), sub.into(), "--scope".into(), "user".into()];
            claude_args.extend(args[1..].iter().cloned());
            let out = fleet::add_and_propagate(
                &accs,
                Sub::Mcp,
                |_| name.iter().cloned().collect(),
                |src| {
                    if already {
                        let n = name.as_deref().unwrap_or_default();
                        println!(
                            "houston: account-{} already has mcp server {n:?}; copying ITS definition to the accounts \
                             that lack or differ from it (to change it: houston mcp rm {n}, then add it again)",
                            src.id
                        );
                        return Ok(());
                    }
                    let status = fleet::run_claude(src, &claude_args).context("running claude mcp")?;
                    if !status.success() {
                        // claude already printed why.
                        std::process::exit(status.code().unwrap_or(1));
                    }
                    Ok(())
                },
            )?;
            report_add(Sub::Mcp, &accs, &out, "houston mcp rm")
        }
        Some("rm") | Some("remove") => {
            let name = args.get(1).ok_or_else(|| anyhow!("usage: houston mcp rm <name>"))?;
            let (removed, failed) = patch_everywhere(&accs, Sub::Mcp, &Obj::new(), std::slice::from_ref(name));
            if removed.is_empty() && failed.is_empty() {
                println!("houston: no account has mcp server {name:?}; nothing removed");
            } else if !removed.is_empty() {
                println!(
                    "✓ mcp server {name:?} removed from {} of {} accounts ({})",
                    removed.len(),
                    accs.len(),
                    removed.join(", ")
                );
            }
            if failed.is_empty() {
                Ok(())
            } else {
                Err(anyhow!("{} account(s) could not be updated: {}", failed.len(), failed.join(", ")))
            }
        }
        None | Some("ls") | Some("list") => {
            let per = read_each(&accs, Sub::Mcp);
            let ok: Vec<Obj> = per.iter().filter_map(|r| r.as_ref().ok().cloned()).collect();
            let names = fleet::keys(&ok);
            if names.is_empty() && ok.len() == accs.len() {
                println!("no user-scope MCP servers. Add one:  houston mcp add <name> -- <command>");
                return Ok(());
            }
            print_table("MCP SERVER", &names, &accs, |name, i| match &per[i] {
                Ok(m) if m.contains_key(name) => "✓".into(),
                Ok(_) => "—".into(),
                Err(_) => "?".into(),
            });
            print_unreadable(&accs, &per);
            Ok(())
        }
        Some(other) => Err(anyhow!(
            "unknown mcp subcommand: {other} (add <name> … | add-json <name> <json> | rm <name> | ls)"
        )),
    }
}

/// Every account's map, keeping failures per account (for the tables, where
/// one unreadable account must show as unknown rather than as "has nothing").
fn read_each(accs: &[Account], sub: Sub) -> Vec<std::io::Result<Obj>> {
    accs.iter().map(|a| fleet::read_sub(a, sub)).collect()
}

fn print_unreadable(accs: &[Account], per: &[std::io::Result<Obj>]) {
    for (a, r) in accs.iter().zip(per) {
        if let Err(e) = r {
            println!("? account-{}: could not be read: {e}", a.id);
        }
    }
}

// ------------------------------------------------------------------ plugin --

/// Plugin FILES already land in the shared store (the plugins dir is
/// junctioned), so install/uninstall runs ONCE via the real `claude plugin`;
/// what propagates is the ENABLEMENT (settings.json → enabledPlugins).
///
/// ```text
/// houston plugin install <spec>
/// houston plugin enable|disable <spec>
/// houston plugin uninstall <spec>
/// houston plugin ls
/// houston plugin marketplace <claude plugin marketplace args...>
/// ```
pub fn plugin(args: &[String]) -> anyhow::Result<()> {
    let accs = load_fleet()?;
    match args.first().map(String::as_str) {
        Some("install") => {
            let spec = args.get(1).ok_or_else(|| anyhow!("usage: houston plugin install <spec>"))?;
            // claude may install without touching enablement, so the keys
            // matching the spec are re-asserted from the source: the fleet ends
            // up with the source's enablement either way.
            let out = fleet::add_and_propagate(
                &accs,
                Sub::Plugins,
                |after| fleet::match_plugin_keys(spec, &fleet::keys(std::slice::from_ref(after))),
                |src| {
                    let status = fleet::run_claude(src, &["plugin".into(), "install".into(), spec.clone()])
                        .context("running claude plugin install")?;
                    if !status.success() {
                        std::process::exit(status.code().unwrap_or(1));
                    }
                    Ok(())
                },
            )?;
            report_add(Sub::Plugins, &accs, &out, "houston plugin uninstall")
        }
        Some(verb @ ("enable" | "disable")) => {
            let spec = args.get(1).ok_or_else(|| anyhow!("usage: houston plugin {verb} <spec>"))?;
            let per = read_all(&accs, Sub::Plugins)?;
            let matched = fleet::match_plugin_keys(spec, &fleet::keys(&per));
            if matched.is_empty() {
                return Err(anyhow!("no installed plugin matches {spec:?} (see: houston plugin ls)"));
            }
            let on = verb == "enable";
            let set: Obj = matched.iter().map(|k| (k.clone(), serde_json::json!(on))).collect();
            let (changed, failed) = patch_everywhere(&accs, Sub::Plugins, &set, &[]);
            if failed.is_empty() {
                for k in &matched {
                    println!("✓ plugin {k:?} {verb}d in all {} accounts ({} changed)", accs.len(), changed.len());
                }
                Ok(())
            } else {
                Err(anyhow!("{} account(s) could not be updated: {}", failed.len(), failed.join(", ")))
            }
        }
        Some("uninstall") | Some("rm") => {
            let spec = args.get(1).ok_or_else(|| anyhow!("usage: houston plugin uninstall <spec>"))?;
            let per = read_all(&accs, Sub::Plugins)?;
            let keys = fleet::match_plugin_keys(spec, &fleet::keys(&per));
            // The files are shared, so one uninstall is enough.
            let status = fleet::run_claude(&accs[0], &["plugin".into(), "uninstall".into(), spec.clone()])
                .context("running claude plugin uninstall")?;
            // Enablement is cleared even when claude failed: an entry for a
            // plugin that is gone (or stays installed but off) is harmless to
            // drop, and leaving it is how the accounts drift. The failure is
            // still reported, below, through the exit code.
            let (cleared, failed) = patch_everywhere(&accs, Sub::Plugins, &Obj::new(), &keys);
            if cleared.is_empty() {
                println!("houston: no account had {spec:?} enabled; no enablement to clear");
            } else {
                println!(
                    "✓ plugin {spec:?}: enablement cleared in {} of {} accounts ({})",
                    cleared.len(),
                    accs.len(),
                    cleared.join(", ")
                );
            }
            if !status.success() {
                let code = status.code().unwrap_or(1);
                eprintln!("houston: claude plugin uninstall failed (exit {code}); the plugin files may still be installed");
                std::process::exit(code);
            }
            if failed.is_empty() {
                Ok(())
            } else {
                Err(anyhow!("{} account(s) could not be updated: {}", failed.len(), failed.join(", ")))
            }
        }
        Some("marketplace") => {
            let mut a: Vec<String> = vec!["plugin".into(), "marketplace".into()];
            a.extend(args[1..].iter().cloned());
            let status = fleet::run_claude(&accs[0], &a).context("running claude plugin marketplace")?;
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
            Ok(())
        }
        None | Some("ls") | Some("list") => {
            let per = read_each(&accs, Sub::Plugins);
            let ok: Vec<Obj> = per.iter().filter_map(|r| r.as_ref().ok().cloned()).collect();
            let names = fleet::keys(&ok);
            if names.is_empty() && ok.len() == accs.len() {
                println!("no plugins enabled. Install one:  houston plugin install <spec>");
                return Ok(());
            }
            print_table("PLUGIN", &names, &accs, |name, i| match &per[i] {
                Ok(m) => match m.get(name) {
                    Some(v) if fleet::is_enabled(v) => "on".into(),
                    Some(_) => "off".into(),
                    None => "—".into(),
                },
                Err(_) => "?".into(),
            });
            print_unreadable(&accs, &per);
            Ok(())
        }
        Some(other) => Err(anyhow!(
            "unknown plugin subcommand: {other} \
             (install | enable | disable | uninstall | marketplace | ls)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn scope_check_stops_at_the_double_dash() {
        // `-s project` after `--` is the server's own argument.
        assert!(!asks_for_non_user_scope(&s(&["foo", "--", "mytool", "-s", "project"])));
        assert!(asks_for_non_user_scope(&s(&["foo", "-s", "project", "--", "mytool"])));
        assert!(asks_for_non_user_scope(&s(&["foo", "--scope=local", "--", "x"])));
        assert!(!asks_for_non_user_scope(&s(&["foo", "--scope", "user", "--", "x", "--scope", "local"])));
        assert!(asks_for_non_user_scope(&s(&["foo", "--scope"])), "a scope flag with no value is not user");
    }

    #[test]
    fn sync_key_is_the_positional_argument_wherever_it_sits() {
        assert_eq!(sync_key(&s(&["permissions", "--from", "work"])).as_deref(), Some("permissions"));
        assert_eq!(sync_key(&s(&["--from", "work", "permissions"])).as_deref(), Some("permissions"));
        assert_eq!(sync_key(&s(&["--from", "work", "--apply", "env"])).as_deref(), Some("env"));
        assert_eq!(sync_key(&s(&["--all", "--from", "work"])), None);
    }
}
