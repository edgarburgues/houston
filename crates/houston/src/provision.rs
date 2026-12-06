//! First-run provisioning of houston-basics.
//!
//! Policy:
//!   - Config already exists (`config-v2.json`) → already provisioned; do
//!     nothing. This is the UPDATE path — never re-prompt, never overwrite the
//!     user's config.
//!   - No config yet, but the store shows a prior Houston (v1) install →
//!     enable houston-basics by DEFAULT, silently. Existing users keep the
//!     experience they already have; v2 must not quietly downgrade them.
//!   - No config and a pristine store → a fresh install → ASK once whether to
//!     enable houston-basics. The answer is written to config, so it's asked
//!     exactly once. Non-interactive (piped) fresh installs default to basics
//!     (the recommended experience).

use houston_core::{config::Config, paths};
use std::io::{IsTerminal, Write};

/// Run first-run provisioning. Called before the TUI opens. Returns quietly on
/// every path but the fresh-install prompt.
pub fn ensure_provisioned() {
    if Config::exists() {
        return; // already decided (fresh v2, or an update) — respect it.
    }
    if had_prior_install() {
        // Existing user migrating to v2: batteries on, no questions.
        let _ = Config::basics().save();
        eprintln!("houston: welcome to 2.0 — kept your setup (houston-basics enabled).");
        return;
    }
    // Pristine machine: ask once.
    let cfg = if prompt_basics() { Config::basics() } else { Config::default() };
    let _ = cfg.save();
}

/// Whether the store shows a prior Houston (v1) install — any of its files.
fn had_prior_install() -> bool {
    let store = paths::store_dir();
    ["accounts.json", "store.json", "config.json", "modules.json", "scan-cache.json"]
        .iter()
        .any(|f| store.join(f).exists())
        || store.join("programs").is_dir()
        || store.join("modules").is_dir()
}

/// Ask whether to enable houston-basics. Defaults to YES (Enter, or a
/// non-interactive stdin). Only "n"/"no" declines.
fn prompt_basics() -> bool {
    if !std::io::stdin().is_terminal() {
        return true; // can't ask → the recommended default
    }
    eprintln!("\nWelcome to Houston 2.0.\n");
    eprintln!("Install houston-basics? It sets up the familiar interface — the three");
    eprintln!("columns plus a per-account quota panel and a live git strip. You can");
    eprintln!("always change the layout later in config-v2.json.\n");
    eprint!("Enable houston-basics? [Y/n] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return true;
    }
    !matches!(answer.trim().to_ascii_lowercase().as_str(), "n" | "no")
}

/// `houston provision [--basics|--minimal]` — (re)write the config to a preset,
/// so a user can opt in/out after the fact. Overwrites config-v2.json, after
/// copying the current one aside: a preset replaces the whole layout, and the
/// layout is hours of somebody's tweaking.
///
/// Flags are checked strictly. With `any()`, `--minimall` was ignored and the
/// basics preset overwrote the config — the opposite of what was typed.
pub fn cmd_provision(args: &[String]) -> anyhow::Result<()> {
    let a = crate::args::parse(
        args,
        &crate::args::Spec {
            usage: "houston provision [--basics | --minimal]",
            switches: &[&["--basics"], &["--minimal"]],
            options: &[],
            positional: (0, 0),
        },
    )?;
    let minimal = a.flag("--minimal");
    if minimal && a.flag("--basics") {
        return Err(crate::args::usage_error("--basics and --minimal ask for opposite things"));
    }
    let cfg = if minimal { Config::default() } else { Config::basics() };
    if let Some(bak) = backup_config()? {
        println!("houston: previous config kept at {}", bak.display());
    }
    cfg.save()?;
    println!(
        "houston: wrote {} preset to {}",
        if minimal { "minimal" } else { "houston-basics" },
        houston_core::config::config_path().display()
    );
    Ok(())
}

/// Copy the current config-v2.json to `config-v2.json.bak-<unix secs>` and
/// return where. Timestamped so a second provision never overwrites the backup
/// of the first. `None` when there is no config to keep.
fn backup_config() -> anyhow::Result<Option<std::path::PathBuf>> {
    use anyhow::Context;
    let path = houston_core::config::config_path();
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {} to back it up", path.display())),
    };
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = format!("{}.bak-{secs}", path.file_name().unwrap_or_default().to_string_lossy());
    let mut bak = path.with_file_name(&name);
    // Two runs in the same second must not share a backup either.
    let mut n = 1;
    while bak.exists() {
        bak = path.with_file_name(format!("{name}-{n}"));
        n += 1;
    }
    houston_core::atomic::write(&bak, &bytes).with_context(|| format!("backing up the config to {}", bak.display()))?;
    Ok(Some(bak))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Crate-wide, not module-local: a lock only this module respects would not
    /// stop cli.rs's tests removing HOUSTON_HOME halfway through one of these.
    use crate::TEST_ENV_LOCK as ENV_LOCK;

    #[test]
    fn existing_v1_user_gets_basics_silently() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        // Simulate a v1 install: an accounts.json in the store.
        std::fs::write(tmp.path().join("accounts.json"), "[]").unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };

        assert!(had_prior_install());
        ensure_provisioned();
        // config-v2.json now exists with the basics layout.
        assert!(Config::exists());
        let cfg = Config::load();
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("basics:quota"), "existing users get batteries");

        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }

    #[test]
    fn already_provisioned_is_left_untouched() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };
        // A minimal config already on disk → provisioning must not overwrite it.
        Config::default().save().unwrap();
        ensure_provisioned();
        let json = serde_json::to_string(&Config::load()).unwrap();
        assert!(!json.contains("basics:quota"), "update path must not re-provision");
        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    /// `provision` replaces the whole layout; the one the user had must survive
    /// it, and a second run must not overwrite the first backup.
    #[test]
    fn provision_backs_up_the_config_before_applying_a_preset() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };
        let cfg = houston_core::config::config_path();
        std::fs::write(&cfg, br#"{"hand":"tuned"}"#).unwrap();

        cmd_provision(&v(&["--minimal"])).unwrap();
        cmd_provision(&v(&["--basics"])).unwrap();

        let mut baks: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("config-v2.json.bak-"))
            .collect();
        baks.sort();
        unsafe { std::env::remove_var("HOUSTON_HOME") };
        assert_eq!(baks.len(), 2, "one backup per run: {baks:?}");
        let firsts: Vec<String> =
            baks.iter().map(|n| std::fs::read_to_string(tmp.path().join(n)).unwrap_or_default()).collect();
        assert!(firsts.iter().any(|c| c == r#"{"hand":"tuned"}"#), "the hand-tuned config survives: {firsts:?}");
    }

    /// `--minimall` used to be ignored and apply the basics preset.
    #[test]
    fn an_unknown_flag_writes_nothing() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };
        let err = cmd_provision(&v(&["--minimall"])).expect_err("a typo must not apply a preset");
        let wrote = Config::exists();
        unsafe { std::env::remove_var("HOUSTON_HOME") };
        assert!(err.to_string().contains("--minimall"), "{err}");
        assert!(!wrote, "no config may be written on a usage error");
    }

    #[test]
    fn pristine_store_is_detected_as_fresh() {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };
        assert!(!had_prior_install(), "empty store = fresh install");
        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }
}
