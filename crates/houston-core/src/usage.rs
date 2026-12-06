//! Probes Anthropic's OAuth usage endpoint to balance accounts by quota
//! pressure. Pressure is the effective load of the bottleneck window: each
//! window (5h, 7d) contributes its utilization attenuated by how much of its
//! period is left before the reset — a window about to renew barely counts,
//! one far from reset counts fully — and the account's pressure is the worse
//! of the two. A saturated window that isn't about to reset is a hard blocker.
//! If probing fails, ranking degrades gracefully to least-recently-used.

use crate::accounts::Account;
use crate::flock;
use crate::oauth;
use crate::paths::store_dir;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const USAGE_BETA: &str = "oauth-2025-04-20";

const WIN5H_SECS: f64 = 5.0 * 3600.0;
const WIN7D_SECS: f64 = 7.0 * 24.0 * 3600.0;

/// Utilization (%) at or above which a window blocks the account right now.
///
/// Public because the UI must decide "is this account out?" with the SAME number
/// the launcher uses. Two thresholds would let the display disagree with the
/// behaviour — an account shown as fine that never gets picked, or the reverse.
pub const SATURATED: f64 = 90.0;
/// A saturated window resetting within this is "about to free up"; further out
/// is a hard blocker now.
const SATURATION_GRACE_SECS: i64 = 15 * 60;
/// Probes within this many pressure points count as tied (ties → LRU).
const TIE_BAND: f64 = 2.0;
/// How long a probe waits for another process's refresh of the same account.
const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(10);

/// One account's usage result.
#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub account: Account,
    pub u5: f64,
    pub u7: f64,
    pub reset5: Option<DateTime<Utc>>,
    pub reset7: Option<DateTime<Utc>>,
    pub pressure: f64,
    pub ok: bool,
    /// The failure in words, for people. Empty on success.
    pub err: String,
    /// The failure, typed, for code: what decides whether a login fixes it.
    pub failure: Option<ProbeFailure>,
}

/// Why one account's probe failed. Typed because the remedy depends on it and
/// prose drifts: a rejected refresh token needs a login, an offline laptop
/// needs nothing, and the old string matching told both to log in again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeFailure {
    /// No credential file / no access token.
    NotLoggedIn,
    /// The account has no config dir to hold a credential.
    NoConfigDir,
    /// Expired, and nothing to renew it with.
    NoRefreshToken,
    /// The token endpoint refused the refresh token (and nobody had rotated it
    /// under us). Only a login fixes this.
    RefreshRejected(String),
    /// The usage endpoint keeps refusing the access token after a refresh.
    TokenRejected,
    /// A refresh succeeded but the rotated token could not be saved: the old
    /// one is spent server-side, so the account is stranded until a login.
    Unsaved(String),
    /// Another process held the credential lock for too long.
    Busy(String),
    /// The refresh failed for a reason that is not the token's fault
    /// (network, 5xx, 429, an unreadable answer). Retrying later is the fix.
    RefreshFailed(String),
    /// The usage request itself failed (network, HTTP status, bad JSON).
    Usage(String),
}

impl ProbeFailure {
    /// Whether a login is what fixes this — exactly, by variant.
    pub fn needs_login(&self) -> bool {
        matches!(
            self,
            ProbeFailure::NotLoggedIn
                | ProbeFailure::NoRefreshToken
                | ProbeFailure::RefreshRejected(_)
                | ProbeFailure::TokenRejected
                | ProbeFailure::Unsaved(_)
        )
    }

    /// The sentence shown to the user. Every failure a login fixes names the
    /// command, and carries one of `NEEDS_LOGIN_MARKERS`, so a cache entry read
    /// by an older binary still classifies the same way.
    pub fn message(&self, id: &str) -> String {
        match self {
            ProbeFailure::NotLoggedIn => "no credential (account not logged in)".into(),
            ProbeFailure::NoConfigDir => "account has no config dir".into(),
            ProbeFailure::NoRefreshToken => format!("token expired and no refresh token — re-login: houston run -a {id}"),
            ProbeFailure::RefreshRejected(e) => format!("refresh rejected (re-login: houston run -a {id}): {e}"),
            ProbeFailure::TokenRejected => format!("unauthorized (re-login: houston run -a {id})"),
            ProbeFailure::Unsaved(m) => m.clone(),
            ProbeFailure::Busy(e) => format!("credential busy in another process: {e}"),
            ProbeFailure::RefreshFailed(e) => format!("could not refresh the token, will retry: {e}"),
            ProbeFailure::Usage(e) => e.clone(),
        }
    }

    fn from_refresh(e: oauth::RefreshError) -> Self {
        if e.is_rejected() {
            ProbeFailure::RefreshRejected(e.to_string())
        } else {
            ProbeFailure::RefreshFailed(e.to_string())
        }
    }
}

/// How the usage request itself failed.
enum UsageErr {
    Unauthorized,
    Other(String),
}

struct Windows {
    u5: f64,
    u7: f64,
    r5: Option<DateTime<Utc>>,
    r7: Option<DateTime<Utc>>,
}

/// Where a probe talks to. A struct so tests can point both endpoints at a
/// local server, and shorten how long an `invalid_grant` waits for a rotated
/// credential to land.
struct Endpoints<'a> {
    usage: &'a str,
    token: &'a str,
    settle: Duration,
}

/// How long, after an `invalid_grant`, the credential file is watched for the
/// token another client (Claude Code) rotated a moment earlier.
const ROTATION_SETTLE: Duration = Duration::from_secs(1);

const LIVE: Endpoints<'static> = Endpoints { usage: USAGE_URL, token: oauth::TOKEN_URL, settle: ROTATION_SETTLE };

/// Query usage for a single token. An empty token fails fast.
fn probe_token(url: &str, token: &str, timeout: Duration) -> Result<Windows, UsageErr> {
    if token.is_empty() {
        return Err(UsageErr::Other("no credential (account not logged in)".into()));
    }
    let resp = ureq::get(url)
        .timeout(timeout)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", USAGE_BETA)
        .set("User-Agent", "houston/2.0")
        .call();
    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(401, _)) => return Err(UsageErr::Unauthorized),
        Err(ureq::Error::Status(code, _)) => return Err(UsageErr::Other(format!("usage HTTP {code}"))),
        Err(e) => return Err(UsageErr::Other(format!("usage request failed: {e}"))),
    };
    let text = resp.into_string().map_err(|e| UsageErr::Other(format!("reading usage: {e}")))?;
    parse_usage(&text).map_err(UsageErr::Other)
}

/// Decode the usage endpoint's JSON into the two windows.
///
/// Every field is an Option ON PURPOSE: the endpoint sends an explicit `null`
/// for an untouched window's `resets_at` (and may for `utilization`). Go's json
/// decoder silently treats null as the zero value, so v1 tolerated it; serde's
/// `default` only covers ABSENT fields, so a bare `String` here REJECTS null and
/// fails the whole probe — which is what made healthy accounts read as "off".
/// The same goes for a whole window: some plans (enterprise seats) have no
/// weekly limit and get `"seven_day": null`, so the windows are Options too.
/// Pure, so the shape is unit-tested without the network.
fn parse_usage(text: &str) -> Result<Windows, String> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Win {
        utilization: Option<f64>,
        resets_at: Option<String>,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Resp {
        five_hour: Option<Win>,
        seven_day: Option<Win>,
    }
    let r: Resp = serde_json::from_str(text).map_err(|e| format!("decoding usage: {e}"))?;
    let (five_hour, seven_day) = (r.five_hour.unwrap_or_default(), r.seven_day.unwrap_or_default());
    Ok(Windows {
        u5: five_hour.utilization.unwrap_or(0.0),
        u7: seven_day.utilization.unwrap_or(0.0),
        r5: parse_reset(five_hour.resets_at.as_deref().unwrap_or_default()),
        r7: parse_reset(seven_day.resets_at.as_deref().unwrap_or_default()),
    })
}

fn parse_reset(s: &str) -> Option<DateTime<Utc>> {
    if s.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(s).ok().map(|t| t.with_timezone(&Utc))
}

/// How much of a window's period remains before it resets, clamped to [0,1].
/// Unknown reset yields 0 weight.
fn remaining_fraction(reset: Option<DateTime<Utc>>, now: DateTime<Utc>, period_secs: f64) -> f64 {
    let Some(reset) = reset else { return 0.0 };
    let frac = (reset - now).num_seconds() as f64 / period_secs;
    frac.clamp(0.0, 1.0)
}

/// A saturated window keeps the account unusable beyond the grace period.
fn blocked_for(reset: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    matches!(reset, Some(r) if (r - now).num_seconds() > SATURATION_GRACE_SECS)
}

/// One window's effective load: utilization attenuated by remaining period.
/// Unknown reset → an untouched window (0%) contributes nothing; a used one
/// counts in full (conservative — we can't know how soon it frees up).
fn eff_load(u: f64, reset: Option<DateTime<Utc>>, now: DateTime<Utc>, period_secs: f64) -> f64 {
    if reset.is_none() {
        return u;
    }
    remaining_fraction(reset, now, period_secs) * u
}

/// Effective load of the bottleneck window, with saturated-and-not-resetting
/// windows floored at their own value (a real block can't be discounted away).
fn weighted_pressure(w: &Windows, now: DateTime<Utc>) -> f64 {
    let mut p = eff_load(w.u5, w.r5, now, WIN5H_SECS).max(eff_load(w.u7, w.r7, now, WIN7D_SECS));
    if w.u5 >= SATURATED && blocked_for(w.r5, now) {
        p = p.max(w.u5);
    }
    if w.u7 >= SATURATED && blocked_for(w.r7, now) {
        p = p.max(w.u7);
    }
    p
}

/// Whether a unix-ms expiry has passed, with a margin so a token about to die
/// mid-probe already counts as expired. Zero (unknown) is not expired.
fn expired_ms(ms: i64, now: DateTime<Utc>) -> bool {
    const MARGIN: i64 = 60_000;
    ms != 0 && now.timestamp_millis() > ms - MARGIN
}

/// Renew an account's access token and PERSIST it before returning, serialized
/// across processes by the per-account lock, re-reading the credential under
/// the lock so a token another process just minted is reused instead of
/// burning the rotating refresh token again.
///
/// Claude Code does NOT take Houston's lock, so it can spend the same refresh
/// token a moment before Houston does; Houston then gets `invalid_grant` for a
/// token that was valid when it read it. That is not a reason to ask for a
/// login: the credential file is re-read (briefly polled, since Claude's write
/// can land just after the rejection) and whatever Claude rotated is adopted.
fn refresh_and_save(
    a: &Account,
    stale: &str,
    timeout: Duration,
    now: DateTime<Utc>,
    ep: &Endpoints,
) -> Result<String, ProbeFailure> {
    let lock_path = a.lock_path().ok_or(ProbeFailure::NoConfigDir)?;
    let _lk = flock::acquire(&lock_path, REFRESH_LOCK_WAIT).map_err(|e| ProbeFailure::Busy(e.to_string()))?;
    let c = a.credential().ok_or(ProbeFailure::NotLoggedIn)?;
    if let Some(t) = fresh_other_than(&c, stale, now) {
        return Ok(t); // freshly refreshed elsewhere: reuse
    }
    if c.refresh_token.is_empty() {
        return Err(ProbeFailure::NoRefreshToken);
    }
    let t = match oauth::refresh_at(ep.token, &c.refresh_token, timeout) {
        Ok(t) => t,
        Err(e) if e.is_invalid_grant() => match rotated_meanwhile(a, &c.refresh_token, stale, now, ep.settle) {
            Some(Rotated::Access(t)) => return Ok(t),
            Some(Rotated::Refresh(r)) => oauth::refresh_at(ep.token, &r, timeout).map_err(ProbeFailure::from_refresh)?,
            None => return Err(ProbeFailure::from_refresh(e)),
        },
        Err(e) => return Err(ProbeFailure::from_refresh(e)),
    };
    persist_tokens(a, &t).map_err(ProbeFailure::Unsaved)?;
    Ok(t.access_token)
}

/// The credential's access token, if it is a different one from `stale` and
/// still valid — i.e. somebody else already renewed it.
fn fresh_other_than(c: &crate::accounts::Credential, stale: &str, now: DateTime<Utc>) -> Option<String> {
    (!c.access_token.is_empty() && c.access_token != stale && !expired_ms(c.expires_at, now))
        .then(|| c.access_token.clone())
}

/// What another client left in the credential file after rotating it.
enum Rotated {
    /// A valid access token: use it, no refresh needed.
    Access(String),
    /// Only a new refresh token (its access token is already stale): spend it.
    Refresh(String),
}

/// Watch the credential file for up to `settle` for a refresh token other than
/// the one that was just rejected.
fn rotated_meanwhile(a: &Account, used: &str, stale: &str, now: DateTime<Utc>, settle: Duration) -> Option<Rotated> {
    let deadline = std::time::Instant::now() + settle;
    loop {
        if let Some(c) = a.credential() {
            if !c.refresh_token.is_empty() && c.refresh_token != used {
                return Some(match fresh_other_than(&c, stale, now) {
                    Some(t) => Rotated::Access(t),
                    None => Rotated::Refresh(c.refresh_token),
                });
            }
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The phrases that mean "a login fixes this".
///
/// Classification is by `ProbeFailure` now; these remain the fallback for a
/// reading whose type is unknown — a cache entry written by an older Houston,
/// or a `Usage` built by hand. `ProbeFailure::message` writes one of them into
/// every failure a login fixes, so both paths agree.
const NEEDS_LOGIN_MARKERS: [&str; 2] = ["re-login", "not logged in"];

/// How many times to try writing a freshly refreshed credential.
const PERSIST_TRIES: u32 = 3;

/// Write refreshed tokens, retrying briefly.
///
/// This is the most consequential write in Houston. A refresh **rotates** the
/// token server-side: the old refresh token is spent the instant the new one is
/// issued, so a refresh that succeeds and then fails to persist strands the
/// account until somebody logs in again by hand. The realistic causes of a failed
/// write here are transient — an antivirus holding the file open for a few
/// milliseconds, a momentary sharing violation on Windows — so giving up on the
/// first error is throwing away an account over something that passes on its own.
///
/// If it still fails, the error says exactly what happened and what to run, which
/// is the least a message can do when the state is unrecoverable.
fn persist_tokens(a: &Account, t: &oauth::Tokens) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..PERSIST_TRIES {
        match a.save_tokens(&t.access_token, &t.refresh_token, t.expires_at) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e.to_string();
                if attempt + 1 < PERSIST_TRIES {
                    std::thread::sleep(Duration::from_millis(50 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(format!(
        "the token was refreshed but could NOT be saved after {PERSIST_TRIES} tries ({last}). \
         The old token is already spent, so account {} needs a re-login: houston run -a {}",
        a.id, a.id
    ))
}

/// Fetch one account's usage, transparently refreshing an expired/rejected
/// access token so idle accounts keep reporting real usage between logins.
fn probe_account(a: &Account, timeout: Duration, now: DateTime<Utc>) -> Probe {
    probe_account_at(a, timeout, now, &LIVE)
}

fn probe_account_at(a: &Account, timeout: Duration, now: DateTime<Utc>, ep: &Endpoints) -> Probe {
    let mut p = Probe { account: a.clone(), ..Default::default() };
    match probe_windows(a, timeout, now, ep) {
        Ok(w) => {
            p.pressure = weighted_pressure(&w, now);
            p.u5 = w.u5;
            p.u7 = w.u7;
            p.reset5 = w.r5;
            p.reset7 = w.r7;
            p.ok = true;
        }
        Err(f) => {
            p.err = f.message(&a.id);
            p.failure = Some(f);
        }
    }
    p
}

fn probe_windows(a: &Account, timeout: Duration, now: DateTime<Utc>, ep: &Endpoints) -> Result<Windows, ProbeFailure> {
    let c = a.credential().ok_or(ProbeFailure::NotLoggedIn)?;
    let mut token = c.access_token.clone();
    let mut refreshed = false;
    if expired_ms(c.expires_at, now) {
        token = refresh_and_save(a, &c.access_token, timeout, now, ep)?;
        refreshed = true;
    }
    match probe_token(ep.usage, &token, timeout) {
        Ok(w) => Ok(w),
        // expiresAt said valid but the endpoint rejects it (rotated/revoked):
        // one refresh (reusing an externally refreshed token) then retry. A
        // refresh that FAILS reports its own reason — the old code dropped it
        // and said "unauthorized (re-login)" even for a network error.
        Err(UsageErr::Unauthorized) if !refreshed => {
            let t = refresh_and_save(a, &token, timeout, now, ep)?;
            match probe_token(ep.usage, &t, timeout) {
                Ok(w) => Ok(w),
                Err(UsageErr::Unauthorized) => Err(ProbeFailure::TokenRejected),
                Err(UsageErr::Other(m)) => Err(ProbeFailure::Usage(m)),
            }
        }
        Err(UsageErr::Unauthorized) => Err(ProbeFailure::TokenRejected),
        Err(UsageErr::Other(m)) => Err(ProbeFailure::Usage(m)),
    }
}

/// Probe every account in parallel.
pub fn probe_all(accs: &[Account], timeout: Duration) -> Vec<Probe> {
    let now = Utc::now();
    let handles: Vec<_> = accs
        .iter()
        .map(|a| {
            let a = a.clone(); // moved into the thread (must be 'static)
            std::thread::spawn(move || probe_account(&a, timeout, now))
        })
        .collect();
    handles.into_iter().filter_map(|h| h.join().ok()).collect()
}

/// How an account came to be chosen. Carried with the decision instead of being
/// re-derived by each caller: the journal and `houston usage --pick` must say the
/// same word for the same event, and two independently written explanations
/// would eventually disagree about what actually happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// The user named the account.
    Forced,
    /// Ranked from cached readings — no network involved.
    Cached,
    /// Ranked from a live probe.
    Probed,
    /// No reading anywhere: least-recently-used, which spreads load but knows
    /// nothing about quota.
    LruFallback,
    /// No account is logged in, so the config dir that physically holds the
    /// transcript is used.
    TranscriptOwner,
}

impl Pick {
    /// The token written to the journal.
    pub fn label(self) -> &'static str {
        match self {
            Pick::Forced => "forced",
            Pick::Cached => "cache",
            Pick::Probed => "probe",
            Pick::LruFallback => "lru",
            Pick::TranscriptOwner => "transcript-owner",
        }
    }

    /// The same fact, in a sentence, for a human reading `--pick` or `journal`.
    pub fn explain(self) -> &'static str {
        match self {
            Pick::Forced => "you named this account",
            Pick::Cached => "lowest pressure among usable accounts, from the cached readings",
            Pick::Probed => "lowest pressure among usable accounts, from a live probe",
            Pick::LruFallback => "no quota reading was available, so the least recently used account was taken",
            Pick::TranscriptOwner => "no account is logged in, so the config dir that owns the transcript was used",
        }
    }
}

/// A chosen account, the readings behind it, and how it was chosen.
#[derive(Debug, Clone)]
pub struct Decision {
    pub account: Account,
    pub probes: Vec<Probe>,
    pub how: Pick,
}

/// Select the account to launch: lowest pressure among usable successful
/// probes.
///
/// When NOTHING probes successfully the fallback is the *cache*, not plain LRU.
/// That distinction is the whole difference between "spread the load" and
/// "rotate into an account that has no quota left": a failed probe round says
/// nothing about quota, while the cache still remembers that two accounts are at
/// 100 % of the weekly window. Only with no reading anywhere does LRU decide.
pub fn best(accs: &[Account], timeout: Duration) -> Option<Decision> {
    if accs.is_empty() {
        return None;
    }
    let probes = probe_all(accs, timeout);
    let ok: Vec<&Probe> = probes.iter().filter(|p| p.ok).collect();
    if !ok.is_empty() {
        let account = pick_best(&ok);
        return Some(Decision { account, probes, how: Pick::Probed });
    }
    if let Some(d) = best_cached(accs) {
        // Report the probes we just made (they carry the error text), but the
        // decision itself came from the cache — say so.
        return Some(Decision { probes, ..d });
    }
    Some(Decision { account: lru_first(accs), probes, how: Pick::LruFallback })
}

/// Select an account from the CACHE — no network, no stall, and no extra load on
/// an endpoint that rate-limits.
///
/// `None` when no account has a usable cached reading, which is the caller's cue
/// that a real probe is the only way to decide. Ranking goes through the exact
/// same `pick_best` as a live decision: two ranking paths would eventually
/// disagree, and then the statusline would show one thing while Enter did
/// another.
pub fn best_cached(accs: &[Account]) -> Option<Decision> {
    if accs.is_empty() {
        return None;
    }
    let probes = cached_probes(accs, &read_cache(), Utc::now());
    let ok: Vec<&Probe> = probes.iter().filter(|p| p.ok).collect();
    if ok.is_empty() {
        return None;
    }
    let account = pick_best(&ok);
    Some(Decision { account, probes, how: Pick::Cached })
}

/// Rebuild probe-shaped rows from cached values, pressure included, so cached
/// and live decisions can share one ranking function.
fn cached_probes(accs: &[Account], cache: &Cache, now: DateTime<Utc>) -> Vec<Probe> {
    accs.iter()
        .map(|a| {
            let e = rolled_over(cache.get(&a.id).cloned().unwrap_or_default(), now.timestamp());
            let w = Windows {
                u5: e.u5,
                u7: e.u7,
                r5: (e.r5 != 0).then(|| DateTime::from_timestamp(e.r5, 0)).flatten(),
                r7: (e.r7 != 0).then(|| DateTime::from_timestamp(e.r7, 0)).flatten(),
            };
            Probe {
                account: a.clone(),
                u5: w.u5,
                u7: w.u7,
                reset5: w.r5,
                reset7: w.r7,
                pressure: weighted_pressure(&w, now),
                ok: e.ok,
                // The cached reason if there is one; "no cached reading" only when
                // the cache genuinely holds nothing to explain, which is a
                // different situation from a probe that failed for a known cause.
                err: match (e.ok, e.err.is_empty()) {
                    (_, false) => e.err.clone(),
                    (true, true) => String::new(),
                    (false, true) => "no cached reading".into(),
                },
                failure: None,
            }
        })
        .collect()
}

/// A cached reading as it stands NOW: a window whose reset time has already
/// passed has reset, so its utilization is 0 and its reset unknown.
///
/// Without this a cached 100 % kept an account out of the running long after
/// its window had renewed — `best_cached` skipped accounts that were free,
/// and the quota bars showed them full — until the next successful probe.
fn rolled_over(mut e: CacheEntry, now: i64) -> CacheEntry {
    if e.r5 != 0 && e.r5 <= now {
        e.u5 = 0.0;
        e.r5 = 0;
    }
    if e.r7 != 0 && e.r7 <= now {
        e.u7 = 0.0;
        e.r7 = 0;
    }
    e
}

fn usable_now(p: &Probe) -> bool {
    p.u5 < SATURATED && p.u7 < SATURATED
}

fn pick_best(ok: &[&Probe]) -> Account {
    let usable: Vec<&Probe> = ok.iter().copied().filter(|p| usable_now(p)).collect();
    let pool: Vec<&Probe> = if usable.is_empty() { ok.to_vec() } else { usable };
    let min_pressure = pool.iter().map(|p| p.pressure).fold(f64::INFINITY, f64::min);
    let tied: Vec<Account> = pool
        .iter()
        .filter(|p| p.pressure <= min_pressure + TIE_BAND)
        .map(|p| p.account.clone())
        .collect();
    lru_first(&tied)
}

fn lru_first(accs: &[Account]) -> Account {
    // By time, not by string: `last_use` comes in two formats that do not sort
    // against each other (see `Account::last_use_secs`).
    accs.iter().min_by_key(|a| a.last_use_secs()).cloned().unwrap_or_default()
}

// --- cache for the statusline / quota widget (avoids a probe per render) -----

/// How long a last-known-good value survives consecutive probe failures before
/// the account shows as off. It bridges transient failures (a 429 from probing
/// too often, a network blip) without freezing a stale percentage forever after
/// a logout or a revoked token.
const KEEP_GOOD_MAX_SECS: i64 = 10 * 60;

#[derive(Serialize, Deserialize, Default, Clone)]
struct CacheEntry {
    u5: f64,
    u7: f64,
    ok: bool,
    /// Why the last probe failed, verbatim, empty when it succeeded.
    ///
    /// Cached rather than recomputed because it is the answer to the only
    /// question an account showing "off" raises — *what do I do about it?* — and
    /// the reader (a status line render, `houston usage`) is forbidden from
    /// probing to find out. It used to be captured on `Probe` and dropped on the
    /// way into this struct, so Houston knew the account needed a re-login and
    /// displayed a bare "off".
    ///
    /// Kept even while a last-known-good value is still being served: "the number
    /// is from 4 minutes ago AND the token is now rejected" is two facts, and the
    /// second is the actionable one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    err: String,
    /// Whether `err` is a failure a login fixes, from the typed
    /// `ProbeFailure`. `None` for entries written before it existed (and on
    /// success), which fall back to the wording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    login: Option<bool>,
    /// Unix seconds of the last probe ATTEMPT.
    ts: i64,
    /// Unix seconds of the last SUCCESSFUL probe.
    #[serde(default, skip_serializing_if = "is_zero")]
    good_ts: i64,
    /// Unix seconds at which each window resets (0 = unknown). Cached because
    /// "when does it come back?" is the FIRST thing you want to know about an
    /// account that has no room left, and re-probing to answer it would defeat
    /// the point of the cache.
    #[serde(default, skip_serializing_if = "is_zero")]
    r5: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    r7: i64,
}

/// One account's cached quota, as the UI consumes it.
#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub id: String,
    /// 5-hour window utilization (%).
    pub u5: f64,
    /// 7-day window utilization (%).
    pub u7: f64,
    /// Unix seconds at which each window resets, when the endpoint says.
    pub reset5: Option<i64>,
    pub reset7: Option<i64>,
    /// False when the last probe failed beyond the grace window.
    pub ok: bool,
    /// Why the last probe failed, empty when it succeeded. Present even when `ok`
    /// is still true on a cached value, because a token rejected four minutes ago
    /// is news whether or not the percentage is still being shown.
    pub err: String,
    /// Whether that failure is one a login fixes, as classified when it
    /// happened. `None` = not known (an old cache entry, a hand-built value).
    pub login: Option<bool>,
}

impl Usage {
    /// Whether the cached failure is one a re-login fixes, as opposed to a
    /// network blip or an unknown error.
    ///
    /// One classifier, in core, so the status line and the TUI cannot disagree
    /// about which accounts are asking for a login. The answer is the typed
    /// `ProbeFailure::needs_login` recorded with the failure; only a reading
    /// with no type (written by an older Houston) falls back to the remedy
    /// strings this crate writes (`re-login`, `not logged in`).
    pub fn needs_login(&self) -> bool {
        match self.login {
            Some(b) => b,
            None => NEEDS_LOGIN_MARKERS.iter().any(|m| self.err.contains(m)),
        }
    }
}

impl Usage {
    /// Seconds until the given window resets, if known, still ahead, and no
    /// further away than the window itself allows.
    ///
    /// That last bound is not defensiveness for its own sake: a 5-hour window
    /// cannot reset more than 5 hours from now, and a 7-day one not more than 7
    /// days, so anything beyond is a wrong number rather than a distant one. The
    /// failure it catches is concrete — a `resets_at` in **milliseconds** reads as
    /// an epoch ~50,000 years out and would render as `↻ 95055d`. Claude already
    /// mixes units across its own payloads (`agents --json` reports `startedAt` in
    /// millis), so this is a mistake with a precedent, not a hypothetical.
    ///
    /// Out-of-range returns None — "I cannot say when" — rather than a clamp,
    /// which would state a time Houston does not actually know.
    pub fn resets_in(&self, weekly: bool, now: i64) -> Option<i64> {
        let at = if weekly { self.reset7 } else { self.reset5 }?;
        let left = (at > now).then_some(at - now)?;
        (left <= window_secs(weekly)).then_some(left)
    }

    /// Replace this account's figures with the ones Claude reported for the
    /// session being rendered.
    ///
    /// Only ever applied to the ACTIVE account: the numbers arrive from the
    /// session's own API responses, so they describe that account and no other.
    /// Each field is taken only when present — Claude documents every window as
    /// independently absent, and an absent window must leave the cached value
    /// alone rather than blank a bar that was right.
    ///
    /// `ok` is deliberately untouched. It records whether Houston's own probe
    /// can still reach the endpoint, which is what decides whether the LAUNCHER
    /// trusts this account; a fresh number from a session already running says
    /// nothing about that.
    pub fn overlay(&mut self, live: &LiveWindows) {
        if let Some(v) = live.u5 {
            self.u5 = v;
        }
        if let Some(v) = live.u7 {
            self.u7 = v;
        }
        if live.reset5.is_some() {
            self.reset5 = live.reset5;
        }
        if live.reset7.is_some() {
            self.reset7 = live.reset7;
        }
    }
}

/// The quota Claude pipes into the status line on stdin, for the account that
/// session is signed in as.
///
/// Why this exists: Houston's own figures come from a cache a detached
/// refresher fills, so the account you are actively burning is the one whose
/// number is most likely to be behind — the render cannot probe (see
/// `statusline`), and the refresh it triggers lands one render later. Claude
/// already knows, exactly, and hands it over for free. Every field is optional:
/// `rate_limits` appears only for claude.ai subscribers and only after the
/// session's first API response, and each window may be absent on its own.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LiveWindows {
    pub u5: Option<f64>,
    pub u7: Option<f64>,
    /// Unix **seconds** — the unit Claude documents for `resets_at`, and the
    /// same unit as `Usage::reset5`/`reset7`, so no conversion is right here.
    pub reset5: Option<i64>,
    pub reset7: Option<i64>,
}

impl LiveWindows {
    /// Read `rate_limits` out of the status line's stdin payload.
    ///
    /// Field names are Claude's (`five_hour`/`seven_day`, `used_percentage`,
    /// `resets_at`) and are snake_case where the rest of that payload is too.
    /// Anything missing or of the wrong type reads as absent, never as zero: a
    /// renamed field must degrade to "use the cache", which is what Houston did
    /// before this existed.
    pub fn from_statusline_json(v: &serde_json::Value) -> Self {
        let win = |name: &str| -> (Option<f64>, Option<i64>) {
            let w = v.get("rate_limits").and_then(|r| r.get(name));
            (
                w.and_then(|w| w.get("used_percentage")).and_then(serde_json::Value::as_f64),
                w.and_then(|w| w.get("resets_at")).and_then(serde_json::Value::as_i64),
            )
        };
        let (u5, reset5) = win("five_hour");
        let (u7, reset7) = win("seven_day");
        Self { u5, u7, reset5, reset7 }
    }
}

/// How long each quota window is, which is also the longest a countdown against
/// it can legitimately be.
fn window_secs(weekly: bool) -> i64 {
    if weekly { 7 * 86_400 } else { 5 * 3_600 }
}

/// A compact "comes back in" label: `45m`, `7h`, `6d`. None when unknown or
/// already past.
pub fn resets_in_label(secs: Option<i64>) -> Option<String> {
    let s = secs?;
    if s <= 0 {
        return None;
    }
    Some(if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86_400)
    })
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// When an entry's value was actually probed OK. Entries written before
/// `good_ts` existed fall back to their write time.
fn good_ts(e: &CacheEntry) -> i64 {
    if e.good_ts != 0 {
        e.good_ts
    } else {
        e.ts
    }
}

/// Fold a fresh probe over the previous cache entry: a success refreshes the
/// value and its good_ts; a failure KEEPS the last-known-good value while it's
/// younger than KEEP_GOOD_MAX_SECS, and only then shows the account as off.
fn merge_probe(prev: Option<&CacheEntry>, p: &Probe, now: i64) -> CacheEntry {
    if p.ok {
        return CacheEntry {
            u5: p.u5,
            u7: p.u7,
            ok: true,
            // A success clears the reason: the account is reachable again, and a
            // stale "unauthorized" would keep telling the user to re-login after
            // they already did.
            err: String::new(),
            login: None,
            ts: now,
            good_ts: now,
            r5: p.reset5.map(|t| t.timestamp()).unwrap_or(0),
            r7: p.reset7.map(|t| t.timestamp()).unwrap_or(0),
        };
    }
    if let Some(prev) = prev {
        if prev.ok && now - good_ts(prev) <= KEEP_GOOD_MAX_SECS {
            // Keep the reset times along with the value they belong to — and the
            // fresh failure alongside them, because the grace window hides the
            // problem from `ok` and this is the only place it survives.
            return CacheEntry { ts: now, good_ts: good_ts(prev), err: p.err.clone(), login: failure_login(p), ..prev.clone() };
        }
    }
    CacheEntry { ts: now, err: p.err.clone(), login: failure_login(p), ..Default::default() }
}

/// The typed login verdict of a failed probe, when it has one.
fn failure_login(p: &Probe) -> Option<bool> {
    p.failure.as_ref().map(ProbeFailure::needs_login)
}

fn cache_path() -> std::path::PathBuf {
    store_dir().join("usage-cache-v2.json")
}

type Cache = std::collections::HashMap<String, CacheEntry>;

fn read_cache() -> Cache {
    std::fs::read(cache_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn project(accs: &[Account], cache: &Cache, now: i64) -> Vec<Usage> {
    accs.iter()
        .map(|a| {
            let e = rolled_over(cache.get(&a.id).cloned().unwrap_or_default(), now);
            Usage {
                id: a.id.clone(),
                u5: e.u5,
                u7: e.u7,
                reset5: (e.r5 != 0).then_some(e.r5),
                reset7: (e.r7 != 0).then_some(e.r7),
                ok: e.ok,
                err: e.err,
                login: e.login,
            }
        })
        .collect()
}

/// Accounts whose cached value is older than `ttl` (or missing entirely).
fn stale_ids(accs: &[Account], cache: &Cache, ttl: Duration, now: i64) -> Vec<Account> {
    accs.iter()
        .filter(|a| {
            cache
                .get(&a.id)
                .map(|e| now - e.ts >= ttl.as_secs() as i64)
                .unwrap_or(true)
        })
        .cloned()
        .collect()
}

/// Quota for every account **from cache only** — no network, no locks, nothing
/// that can block or be cancelled mid-flight.
///
/// This is what the statusline calls. Claude debounces the status line at 300 ms
/// and *kills* a script still running when the next update arrives, so a render
/// that probes is a render that can vanish; the answer is to make rendering a
/// read and refreshing somebody else's job (see `spawn_background_refresh`).
/// A value may therefore be stale, which is the right trade: a slightly old
/// percentage beats an empty line.
pub fn read_utilization(accs: &[Account]) -> Vec<Usage> {
    project(accs, &read_cache(), Utc::now().timestamp())
}

/// Whether any account's cached value has aged past `ttl`.
pub fn is_stale(accs: &[Account], ttl: Duration) -> bool {
    !stale_ids(accs, &read_cache(), ttl, Utc::now().timestamp()).is_empty()
}

/// Probe every account staler than `ttl` and rewrite the cache. Blocking: this
/// is the half that talks to the network, so only callers that can afford to
/// wait (the background refresher, the TUI's off-thread refresh, `usage
/// --refresh`) may call it.
pub fn refresh(accs: &[Account], ttl: Duration, timeout: Duration) -> RefreshOutcome {
    refresh_with(accs, ttl, None, |stale| probe_all(stale, timeout))
}

/// How long a forced refresh waits for another refresher to finish.
///
/// Long enough for a routine refresh of every account to complete (probes run
/// in parallel, each bounded by its timeout plus at most one token refresh),
/// short enough that a wedged one cannot hold a hook for minutes.
pub const FORCE_LOCK_WAIT: Duration = Duration::from_secs(30);

/// Re-probe EVERY account now, regardless of how fresh the cache is — what the
/// rate-limit hook and `houston-keepalive` need.
///
/// Unlike `refresh`, this WAITS (up to `FORCE_LOCK_WAIT`) for a refresher that
/// already holds the cache lock and then probes anyway. Single-flighting it the
/// way the statusline's refresh is meant a forced refresh that met a routine one
/// did nothing at all and still exited 0 — the keepalive believed it had kept
/// tokens alive that it never touched.
pub fn force_refresh(accs: &[Account], timeout: Duration) -> RefreshOutcome {
    refresh_with(accs, Duration::ZERO, Some(FORCE_LOCK_WAIT), |stale| probe_all(stale, timeout))
}

/// What a refresh did, so a caller (`usage --refresh`) can turn "nothing
/// worked" into a non-zero exit instead of printing a stale table and
/// reporting success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// Every account's cached value was within its TTL: nothing to do.
    Fresh,
    /// Another process held the refresh lock (and, when forced, kept it past
    /// the wait). Nothing was probed by this call.
    Busy,
    /// This call probed: how many succeeded and how many failed.
    Probed { ok: usize, failed: usize },
}

impl RefreshOutcome {
    /// Every probe this call made failed.
    pub fn all_failed(self) -> bool {
        matches!(self, RefreshOutcome::Probed { ok: 0, failed } if failed > 0)
    }
}

/// `refresh` with the network step injected, so the read/probe/write ordering
/// can be tested without a network.
///
/// The ordering is the entire content of this function, and it is not
/// incidental. `write_cache` replaces the WHOLE map, so every decision and
/// every merge has to be made against the cache as it is at that moment:
///
/// - **Staleness is decided under the lock**, not before it. The pre-check
///   below runs unlocked and is only an optimisation; by the time the lock is
///   ours, a refresher that held it may have already probed exactly what we
///   were about to.
/// - **The probes are folded into a cache re-read AFTER probing.** This is the
///   one that lost data. The old code merged into the snapshot it had taken
///   before the lock, so any entry written in between was dropped on the
///   floor — a `usage --refresh --force` from the rate-limit hook could be
///   erased by a routine refresh landing behind it, which is precisely the
///   case the forcing exists for.
fn refresh_with(
    accs: &[Account],
    ttl: Duration,
    wait: Option<Duration>,
    probe: impl FnOnce(&[Account]) -> Vec<Probe>,
) -> RefreshOutcome {
    // Unlocked pre-check: nothing stale means nothing to do, and this is the
    // common case on a machine that renders a statusline every few hundred ms.
    if stale_ids(accs, &read_cache(), ttl, Utc::now().timestamp()).is_empty() {
        return RefreshOutcome::Fresh;
    }
    // Single-flight across PROCESSES: with several Claude sessions open every
    // one renders a statusline, and the moment the cache goes stale they'd
    // all probe (and possibly refresh tokens) at once — which gets the
    // endpoint to rate-limit us and every account then reads as "off".
    // Whoever wins the lock probes; the rest serve the previous cache.
    let path = cache_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
    let lock_path = path.with_extension("json.lock");
    // A forced refresh waits its turn; a routine one leaves it to the holder.
    let lock = match wait {
        Some(w) => flock::acquire(&lock_path, w).ok(),
        None => flock::try_acquire(&lock_path),
    };
    let Some(_lk) = lock else { return RefreshOutcome::Busy };

    let now = Utc::now().timestamp();
    let stale = stale_ids(accs, &read_cache(), ttl, now);
    if stale.is_empty() {
        return RefreshOutcome::Fresh;
    }
    let probes = probe(&stale);
    let ok = probes.iter().filter(|p| p.ok).count();
    let failed = probes.len() - ok;

    let mut cache = read_cache();
    for p in probes {
        let merged = merge_probe(cache.get(&p.account.id), &p, now);
        cache.insert(p.account.id.clone(), merged);
    }
    write_cache(&cache);
    RefreshOutcome::Probed { ok, failed }
}

// There is deliberately no `cached_utilization(accs, ttl, timeout)` here any
// more. It read the cache AND probed the network in one blocking call, which
// made "just show me the quota" indistinguishable at the call site from "block
// this thread for up to 4 seconds per account" — and both TUI panes duly called
// it from `post_render`, freezing the render loop. Splitting it leaves the two
// halves impossible to confuse: `read_utilization` is a pure cache read, and
// `refresh` is the blocking one, named for what it costs.

// --- background refresh (what keeps a pure-read statusline from freezing) -----

/// How often a background refresh may be *started*, across all processes. The
/// probe itself is single-flighted by the cache lock, so this only exists to
/// stop a burst of renders spawning a burst of processes: while the cache is
/// stale, every session's statusline would otherwise claim it at once.
const SPAWN_THROTTLE: Duration = Duration::from_secs(10);

fn stamp_path() -> std::path::PathBuf {
    store_dir().join("usage-refresh.stamp")
}

/// True at most once per `SPAWN_THROTTLE`, and only when something is stale:
/// the caller that gets `true` owns starting a refresh.
///
/// The stamp is written *before* the refresh runs on purpose. A crashed or
/// killed refresher must not be able to make this return `true` on every
/// subsequent render — the throttle has to hold even when the work never
/// finishes, and the cost of a stamp for a refresh that never happened is one
/// extra stale interval.
pub fn claim_background_refresh(accs: &[Account], ttl: Duration) -> bool {
    let now = Utc::now().timestamp();
    if stale_ids(accs, &read_cache(), ttl, now).is_empty() {
        return false;
    }
    let path = stamp_path();
    let last = std::fs::read_to_string(&path).ok().and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
    if now - last < SPAWN_THROTTLE.as_secs() as i64 {
        return false;
    }
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
    // Through the shared writer, not a third hand-rolled temp+rename.
    let _ = crate::atomic::write(&path, now.to_string().as_bytes());
    true
}

/// Start `houston usage --refresh` detached and return at once.
///
/// Nothing waits for it: the render that spawned it prints the cache as it
/// stands and exits, and the fresh value lands for the *next* render seconds
/// later. If Claude kills the child along with the cancelled parent, nothing is
/// left broken — the cache is written by rename, and the single-flight lock is
/// an OS lock the kernel releases when its owner dies.
///
/// `force` ignores the TTL, which is what a `rate_limit` hook needs: the cache
/// was written seconds ago and is now *known* to be wrong, so respecting its
/// freshness would keep an exhausted account looking free.
pub fn spawn_background_refresh(force: bool) {
    let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("houston"));
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["usage", "--refresh"]);
    if force {
        cmd.arg("--force");
    }
    cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        // The statusline renders with no console of its own; without these the
        // refresher would flash a window every minute of every session.
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    let _ = cmd.spawn();
}

/// Write the cache atomically (see `atomic`: unique temp + rename). A failed
/// write is dropped rather than reported — the cache is an optimisation, and the
/// next refresh tries again.
fn write_cache(cache: &std::collections::HashMap<String, CacheEntry>) {
    let Ok(b) = serde_json::to_vec(cache) else { return };
    let _ = crate::atomic::write(&cache_path(), &b);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(hours_from_now: i64, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        Some(now + chrono::Duration::hours(hours_from_now))
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 24, 12, 0, 0).unwrap()
    }

    #[test]
    fn fresh_5h_window_is_attenuated_toward_reset() {
        let n = now();
        // 80% used, resets in ~5min (period 5h) → almost weightless.
        let w = Windows { u5: 80.0, u7: 0.0, r5: Some(n + chrono::Duration::minutes(5)), r7: None };
        assert!(weighted_pressure(&w, n) < 5.0, "a window about to reset barely counts");
    }

    #[test]
    fn saturated_window_far_from_reset_is_a_hard_block() {
        let n = now();
        // 95% used, resets in 4h → floored at its own value despite attenuation.
        let w = Windows { u5: 95.0, u7: 0.0, r5: t(4, n), r7: None };
        assert!(weighted_pressure(&w, n) >= 95.0, "a real block can't be discounted");
    }

    #[test]
    fn unknown_reset_counts_used_window_in_full_but_idle_as_zero() {
        let n = now();
        let idle = Windows { u5: 0.0, u7: 0.0, r5: None, r7: None };
        assert_eq!(weighted_pressure(&idle, n), 0.0);
        let used = Windows { u5: 40.0, u7: 0.0, r5: None, r7: None };
        assert_eq!(weighted_pressure(&used, n), 40.0);
    }

    #[test]
    fn pick_best_prefers_usable_now_then_pressure_then_lru() {
        let mk = |id: &str, u5: f64, u7: f64, pressure: f64, last: &str| Probe {
            account: Account { id: id.into(), last_use: last.into(), ..Default::default() },
            u5,
            u7,
            pressure,
            ok: true,
            ..Default::default()
        };
        // 'maxed' is saturated (unusable now) despite low pressure; 'a'/'b' tie
        // on pressure and 'b' is less-recently-used → wins.
        let maxed = mk("maxed", 95.0, 10.0, 1.0, "@1");
        let a = mk("a", 30.0, 10.0, 30.0, "@9");
        let b = mk("b", 31.0, 10.0, 31.0, "@2");
        let ok = vec![&maxed, &a, &b];
        assert_eq!(pick_best(&ok).id, "b");
    }

    #[test]
    fn null_resets_at_is_tolerated_like_go() {
        // The exact shape that made a healthy account read as "off": an
        // untouched 5h window reports resets_at: null.
        let real = r#"{"five_hour":{"utilization":0.0,"resets_at":null,"limit_dollars":null},
                       "seven_day":{"utilization":100.0,"resets_at":"2026-07-29T12:00:00+00:00"}}"#;
        let w = parse_usage(real).expect("null resets_at must not fail the probe");
        assert_eq!(w.u5, 0.0);
        assert_eq!(w.u7, 100.0);
        assert!(w.r5.is_none(), "null → unknown reset");
        assert!(w.r7.is_some());
        // A null utilization, and missing windows entirely, also degrade to zero.
        let sparse = parse_usage(r#"{"five_hour":{"utilization":null,"resets_at":null}}"#).unwrap();
        assert_eq!((sparse.u5, sparse.u7), (0.0, 0.0));
        assert!(parse_usage("{}").is_ok());
        assert!(parse_usage("not json").is_err());
    }

    #[test]
    fn null_window_is_tolerated() {
        // Enterprise seat with no weekly limit: the whole seven_day is null.
        let real = r#"{"five_hour":{"utilization":40.0,"resets_at":"2026-10-29T16:20:00.072602+00:00"},
                       "seven_day":null,"seven_day_opus":null}"#;
        let w = parse_usage(real).expect("a null window must not fail the probe");
        assert_eq!((w.u5, w.u7), (40.0, 0.0));
        assert!(w.r5.is_some());
        assert!(w.r7.is_none());
    }

    #[test]
    fn failed_probe_keeps_last_good_value_within_grace_then_goes_off() {
        let ok_probe = Probe { u5: 42.0, u7: 7.0, ok: true, ..Default::default() };
        let bad = Probe { ok: false, ..Default::default() };
        // A success records the value and its good_ts.
        let e1 = merge_probe(None, &ok_probe, 1_000);
        assert!(e1.ok && e1.u5 == 42.0 && e1.good_ts == 1_000);
        // A failure 5 min later KEEPS the value (still ok, good_ts preserved).
        let e2 = merge_probe(Some(&e1), &bad, 1_000 + 300);
        assert!(e2.ok, "a transient failure must not immediately read as off");
        assert_eq!(e2.u5, 42.0);
        assert_eq!(e2.good_ts, 1_000);
        // Beyond the grace window it finally goes off.
        let e3 = merge_probe(Some(&e2), &bad, 1_000 + KEEP_GOOD_MAX_SECS + 1);
        assert!(!e3.ok, "a stale-good value must not freeze forever");
        // With no history at all, a failure is off.
        assert!(!merge_probe(None, &bad, 5).ok);
    }

    #[test]
    fn reset_times_survive_the_cache_and_a_transient_failure() {
        let n = now();
        let in_7h = n + chrono::Duration::hours(7);
        let ok_probe = Probe {
            u5: 0.0,
            u7: 100.0,
            reset7: Some(in_7h),
            ok: true,
            ..Default::default()
        };
        let e1 = merge_probe(None, &ok_probe, 1_000);
        assert_eq!(e1.r7, in_7h.timestamp(), "the reset time is cached, not discarded");
        assert_eq!(e1.r5, 0, "an unknown reset stays unknown");

        // A failure inside the grace window keeps the value AND its reset time:
        // reporting "no room" without saying when it returns is the useless half.
        let bad = Probe { ok: false, ..Default::default() };
        let e2 = merge_probe(Some(&e1), &bad, 1_300);
        assert!(e2.ok && e2.u7 == 100.0);
        assert_eq!(e2.r7, in_7h.timestamp());
    }

    #[test]
    fn resets_in_reads_the_right_window_and_ignores_the_past() {
        let u = Usage { u7: 100.0, reset5: Some(1_000), reset7: Some(10_000), ..Default::default() };
        assert_eq!(u.resets_in(true, 4_000), Some(6_000), "weekly window");
        assert_eq!(u.resets_in(false, 500), Some(500), "5h window");
        // A reset already in the past is not a countdown.
        assert_eq!(u.resets_in(false, 4_000), None);
        // An unknown reset yields nothing rather than a bogus 0.
        assert_eq!(Usage::default().resets_in(true, 0), None);
    }

    #[test]
    fn a_reset_further_away_than_its_window_is_not_a_countdown() {
        // The real shape of this bug: `resets_at` arriving in MILLISECONDS. It
        // parses, it is in the future, and it rendered as "↻ 95055d".
        let millis = Usage { reset7: Some(1_800_000_000_000), reset5: Some(1_800_000_000_000), ..Default::default() };
        assert_eq!(millis.resets_in(true, 1_800_000_000), None, "50,000 years is not a weekly reset");
        assert_eq!(millis.resets_in(false, 1_800_000_000), None);

        // The boundary is inclusive: a window that has just reset is legitimately
        // its own full length away.
        let now = 1_000_000;
        let exact = Usage {
            reset7: Some(now + 7 * 86_400),
            reset5: Some(now + 5 * 3_600),
            ..Default::default()
        };
        assert_eq!(exact.resets_in(true, now), Some(7 * 86_400));
        assert_eq!(exact.resets_in(false, now), Some(5 * 3_600));
        // One second past it is not.
        let over = Usage { reset5: Some(now + 5 * 3_600 + 1), ..Default::default() };
        assert_eq!(over.resets_in(false, now), None);
        // …and the same value IS valid against the weekly window, which is longer.
        let as_weekly = Usage { reset7: Some(now + 5 * 3_600 + 1), ..Default::default() };
        assert_eq!(as_weekly.resets_in(true, now), Some(5 * 3_600 + 1));
    }

    /// The failure reason must SURVIVE the cache, because its readers (the status
    /// line render, `houston usage`) are forbidden from probing to find it out.
    /// It used to be captured on `Probe` and dropped on the way in: Houston knew
    /// the account needed a re-login and displayed a bare "off".
    #[test]
    fn the_failure_reason_survives_the_cache() {
        let a = Account { id: "a1".into(), ..Default::default() };
        let failed = Probe { account: a.clone(), ok: false, err: "refresh rejected (re-login): refresh HTTP 400".into(), ..Default::default() };

        // No prior value: the reason is stored, not a blank.
        let e = merge_probe(None, &failed, 1_000);
        assert!(!e.ok);
        assert!(e.err.contains("re-login"), "{}", e.err);

        // Inside the grace window the last good value keeps being served — and
        // the failure is stored ANYWAY. Two facts, and the actionable one is the
        // second: `ok` hides it, this is the only place it survives.
        let good = Probe { account: a.clone(), ok: true, u7: 42.0, ..Default::default() };
        let e1 = merge_probe(None, &good, 1_000);
        let e2 = merge_probe(Some(&e1), &failed, 1_100);
        assert!(e2.ok && e2.u7 == 42.0, "the good value stays");
        assert!(e2.err.contains("HTTP 400"), "and so does the reason: {}", e2.err);

        // A success CLEARS the reason: otherwise it would keep asking for a
        // re-login after the user already did one.
        let e3 = merge_probe(Some(&e2), &good, 1_200);
        assert!(e3.err.is_empty(), "a success clears the reason: {}", e3.err);
    }

    /// The vocabulary `needs_login` recognizes is the one THIS crate writes. If
    /// someone rephrases the error messages above, this is what warns that the
    /// status line would go back to saying "off" where it should say "login".
    #[test]
    fn needs_login_recognizes_the_remedies_we_write() {
        let mk = |err: &str| Usage { err: err.into(), ..Default::default() };
        assert!(mk("refresh rejected (re-login: houston run -a x): refresh HTTP 400").needs_login());
        assert!(mk("token expired and no refresh token — re-login: houston run -a x").needs_login());
        assert!(mk("no credential (account not logged in)").needs_login());
        // A network failure is not fixed by a login, and saying "login" there
        // sends the user to a remedy that cures nothing.
        assert!(!mk("usage request failed: timeout").needs_login());
        assert!(!mk("usage HTTP 500").needs_login());
        assert!(!mk("").needs_login());
        // Every marker is one this module actually writes: a marker nothing
        // emits is a classification that never fires.
        for m in NEEDS_LOGIN_MARKERS {
            assert!(mk(&format!("something {m} something")).needs_login(), "{m}");
        }
    }

    #[test]
    fn live_windows_read_both_windows_out_of_claudes_payload() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"model":{"display_name":"Opus"},
                "rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},
                               "seven_day":{"used_percentage":41.2,"resets_at":1738857600}}}"#,
        )
        .unwrap();
        let l = LiveWindows::from_statusline_json(&v);
        assert_eq!(l.u5, Some(23.5));
        assert_eq!(l.u7, Some(41.2));
        assert_eq!(l.reset5, Some(1_738_425_600));
        assert_eq!(l.reset7, Some(1_738_857_600));
    }

    #[test]
    fn a_missing_window_reads_as_absent_not_as_zero() {
        // Claude documents each window as independently absent, and `rate_limits`
        // itself as absent for non-subscribers and before the first API response.
        // Reading absence as 0.0 would paint a full green bar for an account at
        // 100 % — the worst possible direction to be wrong in.
        let only5: serde_json::Value =
            serde_json::from_str(r#"{"rate_limits":{"five_hour":{"used_percentage":60}}}"#).unwrap();
        let l = LiveWindows::from_statusline_json(&only5);
        assert_eq!(l.u5, Some(60.0));
        assert_eq!(l.u7, None, "the weekly window was not reported");
        assert_eq!(l.reset5, None, "5h was reported without a reset");

        assert_eq!(LiveWindows::from_statusline_json(&serde_json::Value::Null), LiveWindows::default());
        let renamed: serde_json::Value =
            serde_json::from_str(r#"{"rate_limits":{"five_hour":{"pct":60}}}"#).unwrap();
        assert_eq!(LiveWindows::from_statusline_json(&renamed), LiveWindows::default(), "a renamed field falls back to the cache");
    }

    #[test]
    fn overlay_replaces_what_was_reported_and_keeps_the_rest() {
        let mut u = Usage { id: "a1".into(), u5: 10.0, u7: 99.0, reset5: Some(100), reset7: Some(200), ok: true, ..Default::default() };
        u.overlay(&LiveWindows { u7: Some(100.0), reset7: Some(999), ..Default::default() });
        assert_eq!(u.u7, 100.0, "the reported weekly figure wins");
        assert_eq!(u.reset7, Some(999));
        // Untouched: an absent field must not blank a cached value that was right.
        assert_eq!(u.u5, 10.0);
        assert_eq!(u.reset5, Some(100));

        // `ok` is the probe's verdict, not the session's, and stays put: it is
        // what the launcher reads to decide the account can still be reached.
        let mut down = Usage { ok: false, ..Default::default() };
        down.overlay(&LiveWindows { u5: Some(1.0), ..Default::default() });
        assert!(!down.ok);
    }

    #[test]
    fn resets_in_label_scales_the_unit() {
        assert_eq!(resets_in_label(Some(45 * 60)).unwrap(), "45m");
        assert_eq!(resets_in_label(Some(7 * 3600 + 900)).unwrap(), "7h");
        assert_eq!(resets_in_label(Some(6 * 86_400 + 4 * 3600)).unwrap(), "6d");
        // Just under an hour still reads in minutes, not "0h".
        assert_eq!(resets_in_label(Some(3599)).unwrap(), "59m");
        assert!(resets_in_label(None).is_none());
        assert!(resets_in_label(Some(0)).is_none());
        assert!(resets_in_label(Some(-5)).is_none());
    }

    /// The defect this fixes, stated as a test: with two accounts at 100 % of the
    /// weekly window, a decision made from the cache must pick the third one —
    /// every time. Ranking from cached numbers instead of rotating by last-use is
    /// what stops three consecutive resumes landing on three different accounts.
    #[test]
    fn a_cached_decision_skips_saturated_accounts_instead_of_rotating() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };

        let now = Utc::now().timestamp();
        let acc = |id: &str, last: i64| Account { id: id.into(), last_use: format!("@{last}"), ..Default::default() };
        // Exactly this machine's shape: two accounts out for the week (resetting
        // hours away, so the saturation is a real block), one with room. The
        // saturated pair are the LEAST recently used, so plain LRU would pick them.
        let accs = vec![acc("one", 1), acc("two", 2), acc("three", 99)];
        let mut cache = Cache::new();
        for (id, u5, u7, r7) in
            [("one", 0.0, 100.0, now + 8 * 3600), ("two", 0.0, 100.0, now + 4 * 3600), ("three", 17.0, 13.0, 0)]
        {
            cache.insert(id.into(), CacheEntry { u5, u7, ok: true, ts: now, good_ts: now, r5: 0, r7, ..Default::default() });
        }
        write_cache(&cache);

        let d = best_cached(&accs).expect("a cache with readings can decide");
        assert_eq!(d.account.id, "three", "the only account with room wins despite being most recently used");
        assert_eq!(d.how, Pick::Cached, "the decision reports where it came from");
        assert!(d.probes.iter().all(|p| p.ok), "every account had a reading");
        // Repeated decisions are stable — no rotation.
        for _ in 0..3 {
            assert_eq!(best_cached(&accs).unwrap().account.id, "three");
        }

        // With no readings at all the cache must say so rather than guess, so the
        // caller knows a real probe is the only way to decide.
        write_cache(&Cache::new());
        assert!(best_cached(&accs).is_none());
        assert!(best_cached(&[]).is_none());

        // Everything saturated: no account is usable, so it falls back to ranking
        // them all — the least-bad, not nothing.
        let mut cache = Cache::new();
        for (id, u7) in [("one", 100.0), ("two", 95.0), ("three", 99.0)] {
            cache.insert(id.into(), CacheEntry { u5: 0.0, u7, ok: true, ts: now, good_ts: now, r5: 0, r7: now + 3600, ..Default::default() });
        }
        write_cache(&cache);
        assert_eq!(best_cached(&accs).unwrap().account.id, "two", "lowest pressure of a bad lot");

        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }

    /// The unrecoverable case must at least be *explained*: a rotated token that
    /// could not be written means the account is stranded, and the message has to
    /// say so and say what to run.
    #[test]
    fn an_unpersistable_refresh_says_what_it_broke_and_how_to_fix_it() {
        // An account whose credential file does not exist: every save attempt
        // fails, so this also proves the retry loop terminates.
        let a = Account { id: "stranded".into(), config_dir: "Z:\\definitely\\not\\here".into(), ..Default::default() };
        let t = oauth::Tokens { access_token: "a".into(), refresh_token: "r".into(), expires_at: 0 };
        let err = persist_tokens(&a, &t).expect_err("this cannot succeed");
        assert!(err.contains("could NOT be saved"), "{err}");
        assert!(err.contains("already spent"), "the consequence is stated: {err}");
        assert!(err.contains("houston run -a stranded"), "and the fix is a command: {err}");
        // And it must CLASSIFY as needing a login, not just read like it.
        // This is the gravest failure here — the refresh token is spent
        // server-side — and it said "needs a fresh login", which
        // `needs_login` did not match, so the status line never offered the
        // login the message was asking for.
        assert!(
            Usage { err: err.clone(), ..Default::default() }.needs_login(),
            "an unpersistable refresh is exactly when the login prompt must fire: {err}"
        );
    }

    #[test]
    fn stale_ids_covers_missing_old_and_fresh() {
        let now = 10_000;
        let acc = |id: &str| Account { id: id.into(), ..Default::default() };
        let accs = vec![acc("fresh"), acc("old"), acc("unknown")];
        let mut cache = Cache::new();
        cache.insert("fresh".into(), CacheEntry { ts: now - 10, ..Default::default() });
        cache.insert("old".into(), CacheEntry { ts: now - 120, ..Default::default() });
        let stale: Vec<String> = stale_ids(&accs, &cache, Duration::from_secs(60), now).into_iter().map(|a| a.id).collect();
        // An account with no entry at all is stale — otherwise a first run would
        // never probe.
        assert_eq!(stale, vec!["old".to_string(), "unknown".to_string()]);
        // Exactly at the TTL counts as stale (>=), so a 60s TTL refreshes at 60s.
        let at_ttl = stale_ids(&accs[..1], &cache, Duration::from_secs(10), now);
        assert_eq!(at_ttl.len(), 1);
    }

    /// The lost update this fix exists for. `write_cache` replaces the whole
    /// map, so a refresh that folds its probes into a snapshot taken earlier
    /// erases every entry written in the meantime. The real victim was a
    /// `usage --refresh --force` from the rate-limit hook being wiped by a
    /// routine refresh landing behind it.
    #[test]
    fn a_refresh_folds_into_the_cache_as_it_is_after_probing() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };

        let accs = vec![Account { id: "mine".into(), ..Default::default() }];
        let mut seed = Cache::new();
        seed.insert("mine".into(), CacheEntry { ts: 0, ..Default::default() });
        write_cache(&seed);

        // Someone else's forced probe finishes while ours is in flight: it holds
        // no lock by then, having already written and gone. Its entry has to
        // survive our write.
        let probe = |stale: &[Account]| {
            assert_eq!(stale.len(), 1, "only the account with the old ts is stale");
            let mut theirs = read_cache();
            let fresh = CacheEntry { u5: 42.0, ok: true, ts: Utc::now().timestamp(), ..Default::default() };
            theirs.insert("theirs".into(), fresh);
            write_cache(&theirs);
            vec![Probe { account: stale[0].clone(), u5: 7.0, ok: true, ..Default::default() }]
        };
        refresh_with(&accs, Duration::from_secs(60), None, probe);

        let after = read_cache();
        assert_eq!(after.get("theirs").map(|e| e.u5), Some(42.0), "a concurrent entry was erased");
        assert_eq!(after.get("mine").map(|e| e.u5), Some(7.0), "our own probe did not land");

        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }

    /// Deciding staleness under the lock must not turn `--force` (TTL zero) into
    /// a no-op: a cache written one second ago is still worth re-probing when the
    /// caller says so, because "logged in" and "the token still works" are
    /// different questions.
    #[test]
    fn a_forced_refresh_probes_a_cache_that_is_brand_new() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };

        let accs = vec![Account { id: "mine".into(), ..Default::default() }];
        let mut seed = Cache::new();
        seed.insert("mine".into(), CacheEntry { u5: 1.0, ok: true, ts: Utc::now().timestamp(), ..Default::default() });
        write_cache(&seed);

        let mut probed = false;
        refresh_with(&accs, Duration::ZERO, None, |stale| {
            probed = true;
            vec![Probe { account: stale[0].clone(), u5: 9.0, ok: true, ..Default::default() }]
        });
        assert!(probed, "--force must probe regardless of how fresh the cache is");
        assert_eq!(read_cache().get("mine").map(|e| e.u5), Some(9.0));

        // And the same call without forcing leaves that fresh value alone.
        refresh_with(&accs, Duration::from_secs(60), None, |_| panic!("nothing was stale"));

        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }

    /// The statusline renders every few hundred ms in every open session; a
    /// stale cache must produce ONE background refresh, not one per render.
    #[test]
    fn background_refresh_is_claimed_once_per_throttle() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };

        let accs = vec![Account { id: "a".into(), ..Default::default() }];
        // Nothing cached → stale → the first caller claims it, the next does not.
        assert!(claim_background_refresh(&accs, Duration::from_secs(60)));
        assert!(!claim_background_refresh(&accs, Duration::from_secs(60)));
        // A stamp from before the throttle window lets the next render claim again.
        let old = Utc::now().timestamp() - SPAWN_THROTTLE.as_secs() as i64 - 1;
        std::fs::write(stamp_path(), old.to_string()).unwrap();
        assert!(claim_background_refresh(&accs, Duration::from_secs(60)));

        // A fresh cache is never worth refreshing, throttle or not.
        let mut cache = Cache::new();
        cache.insert("a".into(), CacheEntry { ts: Utc::now().timestamp(), ok: true, ..Default::default() });
        write_cache(&cache);
        std::fs::write(stamp_path(), "0").unwrap();
        assert!(!claim_background_refresh(&accs, Duration::from_secs(60)));
        // And a pure read answers from that cache without touching the network.
        assert!(read_utilization(&accs)[0].ok);
        assert!(!is_stale(&accs, Duration::from_secs(60)));

        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }

    #[test]
    fn expired_ms_margin() {
        let n = now();
        assert!(!expired_ms(0, n)); // unknown → not expired
        assert!(expired_ms(n.timestamp_millis() - 1, n)); // past
        assert!(!expired_ms(n.timestamp_millis() + 120_000, n)); // 2min out → fine
        assert!(expired_ms(n.timestamp_millis() + 30_000, n)); // 30s out → within margin
    }

    // --- refresh_and_save / probe_account against a local HTTP server --------

    /// One request as the fake server sees it.
    struct Req {
        path: String,
        auth: String,
        body: String,
    }

    /// A tiny HTTP/1.1 server on 127.0.0.1 that answers every request with
    /// `handler`. It lives for the rest of the test process (detached thread),
    /// which is fine: each test gets its own port.
    fn serve(handler: impl Fn(&Req) -> (u16, String) + Send + 'static) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    continue;
                }
                let path = first.split_whitespace().nth(1).unwrap_or_default().to_string();
                let (mut auth, mut len) = (String::new(), 0usize);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if lower.starts_with("authorization:") {
                        auth = line["authorization:".len()..].trim().to_string();
                    } else if lower.starts_with("content-length:") {
                        len = line["content-length:".len()..].trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let req = Req { path, auth, body: String::from_utf8_lossy(&body).into_owned() };
                let (status, out) = handler(&req);
                let mut s = stream;
                let _ = write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
            }
        });
        format!("http://{addr}")
    }

    /// An account whose `.credentials.json` holds the given tokens.
    fn logged_in(dir: &std::path::Path, access: &str, refresh: &str, expires_at: i64) -> Account {
        let cfg = dir.join("acct");
        std::fs::create_dir_all(&cfg).unwrap();
        write_creds(&cfg, access, refresh, expires_at);
        Account { id: "acct".into(), config_dir: cfg.to_string_lossy().into_owned(), ..Default::default() }
    }

    fn write_creds(cfg: &std::path::Path, access: &str, refresh: &str, expires_at: i64) {
        let v = serde_json::json!({"claudeAiOauth": {"accessToken": access, "refreshToken": refresh, "expiresAt": expires_at, "scopes": ["user:inference"]}});
        std::fs::write(cfg.join(".credentials.json"), v.to_string()).unwrap();
    }

    const USAGE_OK: &str = r#"{"five_hour":{"utilization":12,"resets_at":null},"seven_day":null}"#;

    fn far() -> i64 {
        Utc::now().timestamp_millis() + 3_600_000
    }

    fn eps(base: &str) -> (String, String) {
        (format!("{base}/usage"), format!("{base}/token"))
    }

    /// The happy refresh path end to end: the endpoint rejects a token whose
    /// expiresAt still looks valid, Houston refreshes once, retries with the
    /// new token, and PERSISTS the rotated refresh token.
    #[test]
    fn a_401_refreshes_once_retries_and_persists_the_rotated_token() {
        let base = serve(|r| match (r.path.as_str(), r.auth.as_str()) {
            ("/usage", "Bearer new") => (200, USAGE_OK.into()),
            ("/usage", _) => (401, "{}".into()),
            ("/token", _) if r.body.contains("\"r1\"") => {
                (200, r#"{"access_token":"new","refresh_token":"r2","expires_in":3600}"#.into())
            }
            _ => (400, r#"{"error":"invalid_grant"}"#.into()),
        });
        let (u, t) = eps(&base);
        let tmp = tempfile::tempdir().unwrap();
        let a = logged_in(tmp.path(), "old", "r1", far());

        let p = probe_account_at(&a, Duration::from_secs(5), Utc::now(), &Endpoints { usage: &u, token: &t, settle: Duration::ZERO });
        assert!(p.ok, "{} {:?}", p.err, p.failure);
        assert_eq!(p.u5, 12.0);
        let c = a.credential().unwrap();
        assert_eq!((c.access_token.as_str(), c.refresh_token.as_str()), ("new", "r2"), "the rotation was saved");
    }

    /// Each failure lands in the right class, and only the ones a login fixes
    /// say "login". The old code labelled every refresh failure "re-login" —
    /// an offline laptop included — and threw the refresh error away on the
    /// 401 path, reporting "unauthorized (re-login)" for a network failure.
    #[test]
    fn failures_are_classified_and_only_login_ones_ask_for_login() {
        let tmp = tempfile::tempdir().unwrap();
        let expired = Utc::now().timestamp_millis() - 3_600_000;
        let probe = |a: &Account, u: &str, t: &str| {
            probe_account_at(a, Duration::from_secs(2), Utc::now(), &Endpoints { usage: u, token: t, settle: Duration::from_millis(100) })
        };
        // A port nothing listens on: bind, note it, close.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };

        // Expired token, token endpoint unreachable → transient.
        let a = logged_in(tmp.path(), "old", "r1", expired);
        let p = probe(&a, &format!("{dead}/usage"), &format!("{dead}/token"));
        assert!(matches!(p.failure, Some(ProbeFailure::RefreshFailed(_))), "{:?}", p.failure);
        assert!(!p.failure.as_ref().unwrap().needs_login(), "offline is not a login problem: {}", p.err);

        // Expired token, refresh token rejected and nobody rotated it → login.
        let base = serve(|r| match r.path.as_str() {
            "/token" => (400, r#"{"error":"invalid_grant"}"#.into()),
            _ => (200, USAGE_OK.into()),
        });
        let (u, t) = eps(&base);
        let a = logged_in(tmp.path(), "old", "r1", expired);
        let p = probe(&a, &u, &t);
        assert!(matches!(p.failure, Some(ProbeFailure::RefreshRejected(_))), "{:?}", p.failure);
        assert!(p.failure.as_ref().unwrap().needs_login());
        assert!(p.err.contains("houston run -a acct"), "{}", p.err);

        // Token endpoint 503 → transient.
        let base = serve(|r| match r.path.as_str() {
            "/token" => (503, "{}".into()),
            _ => (200, USAGE_OK.into()),
        });
        let (u, t) = eps(&base);
        let a = logged_in(tmp.path(), "old", "r1", expired);
        let p = probe(&a, &u, &t);
        assert!(matches!(p.failure, Some(ProbeFailure::RefreshFailed(_))), "{:?}", p.failure);

        // A 401 whose refresh then fails on the network reports the NETWORK.
        let base = serve(|_| (401, "{}".into()));
        let a = logged_in(tmp.path(), "old", "r1", far());
        let p = probe(&a, &format!("{base}/usage"), &format!("{dead}/token"));
        assert!(matches!(p.failure, Some(ProbeFailure::RefreshFailed(_))), "{:?}", p.failure);
        assert!(!p.err.contains("re-login"), "{}", p.err);

        // A 401 that survives a successful refresh is the token's fault.
        let base = serve(|r| match r.path.as_str() {
            "/token" => (200, r#"{"access_token":"new","refresh_token":"r2","expires_in":3600}"#.into()),
            _ => (401, "{}".into()),
        });
        let (u, t) = eps(&base);
        let a = logged_in(tmp.path(), "old", "r1", far());
        assert_eq!(probe(&a, &u, &t).failure, Some(ProbeFailure::TokenRejected));

        // Usage endpoint down → transient, not login.
        let base = serve(|_| (500, "{}".into()));
        let (u, t) = eps(&base);
        let a = logged_in(tmp.path(), "old", "r1", far());
        let p = probe(&a, &u, &t);
        assert_eq!(p.failure, Some(ProbeFailure::Usage("usage HTTP 500".into())));

        // No credential at all.
        let none = Account { id: "none".into(), config_dir: tmp.path().join("nobody").to_string_lossy().into_owned(), ..Default::default() };
        assert_eq!(probe(&none, &u, &t).failure, Some(ProbeFailure::NotLoggedIn));
    }

    /// The race with Claude Code, which does not take Houston's lock: Claude
    /// spends refresh token r1 a moment before Houston does, so Houston gets
    /// invalid_grant for a token that was valid when it read it. Houston must
    /// re-read the credential and adopt what Claude wrote, not ask for a login.
    #[test]
    fn an_invalid_grant_adopts_the_token_claude_rotated_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let expired = Utc::now().timestamp_millis() - 3_600_000;
        let a = logged_in(tmp.path(), "old", "r1", expired);
        let cfg = a.resolve_config_dir().unwrap();
        let base = serve(move |r| match (r.path.as_str(), r.auth.as_str()) {
            ("/token", _) => {
                // "Claude" wins the race: it writes its rotated pair, and the
                // server then rejects Houston's now-spent r1.
                write_creds(&cfg, "fresh", "r2", Utc::now().timestamp_millis() + 3_600_000);
                (400, r#"{"error":"invalid_grant"}"#.into())
            }
            ("/usage", "Bearer fresh") => (200, USAGE_OK.into()),
            _ => (401, "{}".into()),
        });
        let (u, t) = eps(&base);
        let p = probe_account_at(&a, Duration::from_secs(5), Utc::now(), &Endpoints { usage: &u, token: &t, settle: Duration::from_secs(1) });
        assert!(p.ok, "the rotated token should have been adopted: {} {:?}", p.err, p.failure);
        let c = a.credential().unwrap();
        assert_eq!(c.refresh_token, "r2", "Claude's rotation is left as it wrote it");
    }

    /// The typed verdict travels through the cache: a transient failure whose
    /// wording happens to mention a login marker does not ask for one, and a
    /// legacy entry with no verdict still classifies by its words.
    #[test]
    fn the_login_verdict_is_cached_typed() {
        let a = Account { id: "a1".into(), ..Default::default() };
        let off = Probe { account: a.clone(), err: "could not refresh: proxy says not logged in".into(), failure: Some(ProbeFailure::RefreshFailed("x".into())), ..Default::default() };
        let e = merge_probe(None, &off, 1_000);
        let u = project(std::slice::from_ref(&a), &Cache::from([("a1".to_string(), e)]), 1_000);
        assert!(!u[0].needs_login(), "typed transient failure, whatever the words say");
        let dead = Probe { account: a.clone(), err: "x".into(), failure: Some(ProbeFailure::TokenRejected), ..Default::default() };
        let e = merge_probe(None, &dead, 1_000);
        assert_eq!(e.login, Some(true));
        let legacy = CacheEntry { err: "refresh rejected (re-login: …)".into(), ..Default::default() };
        let u = project(std::slice::from_ref(&a), &Cache::from([("a1".to_string(), legacy)]), 1_000);
        assert!(u[0].needs_login(), "an old entry falls back to the wording");
    }

    /// A cached window whose reset has passed has reset: the account must be
    /// usable from the cache again instead of being skipped until a probe.
    #[test]
    fn a_cached_reset_that_has_passed_frees_the_window() {
        let now = 1_000_000;
        let acc = |id: &str, last: i64| Account { id: id.into(), last_use: format!("@{last}"), ..Default::default() };
        let accs = vec![acc("was-full", 1), acc("busy", 2)];
        let mut cache = Cache::new();
        cache.insert("was-full".into(), CacheEntry { u7: 100.0, r7: now - 60, ok: true, ts: now - 600, ..Default::default() });
        cache.insert("busy".into(), CacheEntry { u5: 60.0, r5: now + 3600, ok: true, ts: now, ..Default::default() });
        let probes = cached_probes(&accs, &cache, DateTime::from_timestamp(now, 0).unwrap());
        assert_eq!(probes[0].u7, 0.0, "the weekly window renewed a minute ago");
        let ok: Vec<&Probe> = probes.iter().collect();
        assert_eq!(pick_best(&ok).id, "was-full");
        let u = project(&accs, &cache, now);
        assert_eq!((u[0].u7, u[0].reset7), (0.0, None), "the bars agree with the launcher");
        assert_eq!(u[1].u5, 60.0, "a window still running keeps its value");
    }

    /// A forced refresh that meets a running one WAITS and then probes; it
    /// used to return at once having done nothing (and `usage --refresh
    /// --force` exited 0). A routine refresh still leaves it to the holder.
    #[test]
    fn a_forced_refresh_waits_for_a_busy_lock_instead_of_doing_nothing() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };

        let accs = vec![Account { id: "mine".into(), ..Default::default() }];
        let lock_path = cache_path().with_extension("json.lock");
        let held = flock::try_acquire(&lock_path).expect("lock is free");

        let routine = refresh_with(&accs, Duration::ZERO, None, |_| panic!("a routine refresh must not wait or probe"));
        assert_eq!(routine, RefreshOutcome::Busy);

        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        let forced = refresh_with(&accs, Duration::ZERO, Some(Duration::from_secs(5)), |stale| {
            vec![Probe { account: stale[0].clone(), ok: false, err: "down".into(), ..Default::default() }]
        });
        release.join().unwrap();
        assert_eq!(forced, RefreshOutcome::Probed { ok: 0, failed: 1 });
        assert!(forced.all_failed(), "and the caller can tell every probe failed");
        assert!(!RefreshOutcome::Probed { ok: 1, failed: 1 }.all_failed());
        assert!(!RefreshOutcome::Fresh.all_failed());

        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }

    #[test]
    fn lru_orders_by_time_across_last_use_formats() {
        // An RFC3339 stamp (v1) sorts before every `@…` one as a string, so it
        // was "least recently used" forever even when it was the newest.
        let accs = vec![
            Account { id: "v1-recent".into(), last_use: "2099-01-01T00:00:00Z".into(), ..Default::default() },
            Account { id: "v2-old".into(), last_use: "@1000".into(), ..Default::default() },
        ];
        assert_eq!(lru_first(&accs).id, "v2-old");
    }
}
