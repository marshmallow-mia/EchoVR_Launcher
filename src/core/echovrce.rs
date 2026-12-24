//! EchoVRCE (echovrce.com), the community's game service: signing the launcher in to your
//! account, keeping that session renewed, and reading the account.
//!
//! * Sign in: the launcher asks for a code, you approve it on `echovrce.com/login/device`
//!   (opened with the code filled in), and the launcher picks the session up ([`poll`]). Or
//!   with Discord on echovrce.com's own login page in the launcher's web view (Windows,
//!   macOS), which hands the session over; or with your Discord ID and EchoVRCE password
//!   ([`password_sign_in`]). Tokens can also be pasted.
//! * The token is renewed before it runs out; the refresh token rotates every time. Only
//!   the launcher renews it: the site inside the window gets the token alone.
//! * The calls need no API key (since EchoVRCE's new servers of December 2026).
//! * The session is kept in the Windows Credential Manager (on macOS and Linux in a file
//!   only the user can read) and never logged.
//! * Sessions run out by EchoVRCE's clock, not the computer's ([`now`]): a computer clock
//!   that is hours off would make every session look ended.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::http;

pub mod game;

/// The website.
pub const WEB: &str = "https://echovrce.com";
/// The API the website itself uses.
const API: &str = "https://echovrce.com/nk/v2";
/// Signs in with a Discord ID and password, or renews a session with its refresh token.
const PASSWORD_URL: &str = "https://g.echovrce.com/v2/rpc/account/authenticate/password?unwrap";
/// Sign-in codes: asking for one, whether it was approved, and renewing its session.
const DEVICE_URL: &str = "https://g.echovrce.com/v2/rpc/device/auth";
/// Renew the session when it has less than this left.
pub const MARGIN: Duration = Duration::from_secs(300);
/// How long one call may take.
const TIMEOUT: Duration = Duration::from_secs(20);

/// The session ended and couldn't be renewed: sign in again.
#[derive(Debug, thiserror::Error)]
#[error("Your EchoVRCE session has ended. Sign in again.")]
pub struct SignedOut;

/// Whether `e` means signing in again is the only way on.
pub fn is_signed_out(e: &anyhow::Error) -> bool {
    e.downcast_ref::<SignedOut>().is_some()
}

/// EchoVRCE isn't answering: it couldn't be reached, or it answered with a server error
/// (5xx) or "too many requests" (429). Nothing is wrong with the session or the code:
/// trying again later can work.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Unavailable(pub String);

/// Whether `e` means EchoVRCE isn't answering right now ([`Unavailable`]).
pub fn is_unavailable(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Unavailable>().is_some()
}

/// Pure: whether an answer's `status` means EchoVRCE isn't answering right now.
pub fn unavailable_status(status: u16) -> bool {
    status >= 500 || status == 429
}

fn unavailable(status: u16, body: &Value) -> anyhow::Error {
    let detail = match message(body) {
        m if m == "no details" => String::new(),
        m => format!(": {m}"),
    };
    Unavailable(format!(
        "EchoVRCE isn't answering right now ({status}{detail})"
    ))
    .into()
}

/// A session: the token calls use, and the refresh token that renews it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print a token.
        f.debug_struct("Tokens")
            .field("expires", &self.expires())
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "…"))
            .finish()
    }
}

impl Tokens {
    /// When the token runs out (Unix seconds), from its JWT payload.
    pub fn expires(&self) -> Option<i64> {
        jwt_exp(&self.token)
    }

    /// Whether the token is good for at least `MARGIN` more.
    pub fn fresh(&self, now: i64) -> bool {
        self.expires()
            .is_some_and(|exp| exp - now > MARGIN.as_secs() as i64)
    }
}

/// A JWT's expiry (Unix seconds).
pub fn jwt_exp(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()?
        .get("exp")?
        .as_i64()
}

// ---- EchoVRCE's clock ----

/// How far EchoVRCE's clock is ahead of this computer's (seconds; negative: behind), from
/// the `Date` of its last answer; [`NO_OFFSET`] until it has answered.
static CLOCK_OFFSET: AtomicI64 = AtomicI64::new(NO_OFFSET);
const NO_OFFSET: i64 = i64::MIN;
/// A clock off by less than this counts as right.
const CLOCK_SLACK: i64 = 120;

/// Now by EchoVRCE's clock (Unix seconds), which its sessions run out by. This computer's
/// clock until EchoVRCE has answered once.
pub fn now() -> i64 {
    local_now() + clock_offset().unwrap_or(0)
}

/// How far EchoVRCE's clock is ahead of this computer's, once it has answered.
pub fn clock_offset() -> Option<i64> {
    Some(CLOCK_OFFSET.load(Ordering::Relaxed)).filter(|&o| o != NO_OFFSET)
}

/// This computer's clock off by `offset` (as [`clock_offset`]) in words, "4 h 0 min
/// ahead"; `None` when it is right.
pub fn clock_off(offset: i64) -> Option<String> {
    if offset.abs() < CLOCK_SLACK {
        return None;
    }
    let way = if offset < 0 { "ahead" } else { "behind" };
    let min = (offset.abs() + 30) / 60;
    Some(match min {
        m if m >= 60 => format!("{} h {} min {way}", m / 60, m % 60),
        m => format!("{m} min {way}"),
    })
}

fn local_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Takes EchoVRCE's clock from an answer's `Date`; says so in the log when this computer's
/// is off (and again when that changes).
fn note_clock(date: Option<&reqwest::header::HeaderValue>) {
    let Some(server) = date.and_then(|d| d.to_str().ok()).and_then(http_date) else {
        return;
    };
    let offset = server - local_now();
    let before = CLOCK_OFFSET.swap(offset, Ordering::Relaxed);
    let was = if before == NO_OFFSET { 0 } else { before };
    if (offset - was).abs() < CLOCK_SLACK {
        return;
    }
    match clock_off(offset) {
        Some(off) => tracing::warn!(
            "this computer's clock is {off} of EchoVRCE's: sessions are timed by EchoVRCE's"
        ),
        None => tracing::info!("this computer's clock agrees with EchoVRCE's again"),
    }
}

/// Pure: an HTTP `Date` ("Sat, 10 Oct 2026 16:41:29 GMT") in Unix seconds.
fn http_date(s: &str) -> Option<i64> {
    let format = time::format_description::parse_borrowed::<1>(
        "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT",
    )
    .ok()?;
    time::PrimitiveDateTime::parse(s.trim(), &format)
        .ok()
        .map(|t| t.assume_utc().unix_timestamp())
}

// ---- tokens entered by hand ----

/// Reads pasted credentials: a JSON object or `key=value` lines with a token and/or a
/// refresh token (common spellings), an `authorization: Bearer …` header, or one bare
/// token (a JWT is the session token, anything else a refresh token). `None` when there
/// is no token in it.
pub fn parse_pasted(text: &str) -> Option<(Option<String>, Option<String>)> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut token = None;
    let mut refresh = None;
    let mut take = |key: &str, value: &str| {
        let k: String = key
            .to_ascii_lowercase()
            .chars()
            .filter(char::is_ascii_alphabetic)
            .collect();
        let v = value.trim().trim_matches(['"', '\'']).trim();
        if v.is_empty() {
            return;
        }
        if k == "authorization" {
            if let Some(b) = v
                .strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
            {
                token.get_or_insert(b.trim().to_string());
            }
        } else if matches!(k.as_str(), "refreshtoken" | "refresh" | "rt") {
            refresh.get_or_insert(v.to_string());
        } else if matches!(
            k.as_str(),
            "token" | "jwt" | "accesstoken" | "sessiontoken" | "authtoken"
        ) {
            token.get_or_insert(v.to_string());
        }
    };
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) {
        for (k, v) in &map {
            match v {
                Value::String(s) => take(k, s),
                Value::Object(inner) => {
                    for (k, v) in inner {
                        if let Value::String(s) = v {
                            take(k, s);
                        }
                    }
                }
                _ => {}
            }
        }
    } else {
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        for line in &lines {
            if let Some((k, v)) = line.split_once([':', '=']) {
                take(k.trim(), v);
            }
        }
        if token.is_none() && refresh.is_none() && lines.len() == 1 {
            let only = lines[0].trim_matches(['"', '\'']);
            if let Some(b) = only.strip_prefix("Bearer ") {
                token = Some(b.trim().to_string());
            } else if only.starts_with("eyJ") && only.matches('.').count() == 2 {
                token = Some(only.to_string());
            } else if !only.contains(char::is_whitespace) {
                refresh = Some(only.to_string());
            }
        }
    }
    (token.is_some() || refresh.is_some()).then_some((token, refresh))
}

// ---- the API ----

/// One call: (status, JSON body or `null`). `auth` is an `Authorization` header value.
fn call(
    method: reqwest::Method,
    url: &str,
    body: Option<&Value>,
    auth: Option<&str>,
) -> Result<(u16, Value)> {
    http::block_on(async {
        let mut req = http::client().request(method, url).timeout(TIMEOUT);
        if let Some(b) = body {
            req = req.json(b);
        }
        if let Some(a) = auth {
            req = req.header(reqwest::header::AUTHORIZATION, a);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow!(Unavailable(format!("EchoVRCE couldn't be reached: {e}"))))?;
        note_clock(resp.headers().get(reqwest::header::DATE));
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    })
}

fn message(body: &Value) -> String {
    ["message", "error"]
        .iter()
        .find_map(|k| body.get(k).and_then(Value::as_str))
        .unwrap_or("no details")
        .chars()
        .take(160)
        .collect()
}

/// The tokens in an answer, if there are any.
fn tokens_in(body: &Value) -> Option<Tokens> {
    let s = |k: &str| body.get(k).and_then(Value::as_str).map(str::to_string);
    let token = s("token").or_else(|| s("access_token"))?;
    Some(Tokens {
        token,
        refresh_token: s("refresh_token").or_else(|| s("refreshToken")),
    })
}

// ---- signing in with a code ----

/// A sign-in code to approve on echovrce.com.
#[derive(Debug, Clone)]
pub struct DeviceCode {
    pub code: String,
    /// How long it can be approved for.
    pub expires_in: Duration,
}

/// Asks for a sign-in code.
pub fn request_code() -> Result<DeviceCode> {
    let (status, body) = device("request", &json!({}))?;
    if unavailable_status(status) {
        return Err(unavailable(status, &body));
    }
    let code = body.get("code").and_then(Value::as_str);
    let Some(code) = code.filter(|_| status == 200) else {
        bail!(
            "EchoVRCE didn't give a sign-in code ({status}: {}).",
            message(&body)
        );
    };
    let left = body.get("expires_in").and_then(Value::as_u64);
    Ok(DeviceCode {
        code: code.to_string(),
        expires_in: Duration::from_secs(left.unwrap_or(300)),
    })
}

/// One of the calls about codes: `request` or `poll`.
fn device(name: &str, body: &Value) -> Result<(u16, Value)> {
    call(
        reqwest::Method::POST,
        &format!("{DEVICE_URL}/{name}?unwrap"),
        Some(body),
        None,
    )
}

/// The page that approves `code`, with it filled in.
pub fn approve_url(code: &str) -> String {
    let plain: String = code.chars().filter(char::is_ascii_alphanumeric).collect();
    format!("{WEB}/login/device?code={plain}")
}

/// What polling a device code found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Poll {
    /// Not approved yet.
    Pending,
    Approved(Tokens),
}

/// Whether `code` was approved, and the session it gave.
pub fn poll(code: &str) -> Result<Poll> {
    let (status, body) = device("poll", &json!({ "code": code }))?;
    poll_answer(status, &body)
}

/// Pure: what an answer to a poll means. EchoVRCE not answering ([`Unavailable`]) isn't
/// the code's fault: the caller asks again.
fn poll_answer(status: u16, body: &Value) -> Result<Poll> {
    match (status, tokens_in(body)) {
        (200, Some(t)) => Ok(Poll::Approved(t)),
        (200, None) if body.get("status").and_then(Value::as_str) == Some("pending") => {
            Ok(Poll::Pending)
        }
        (s, _) if unavailable_status(s) => Err(unavailable(s, body)),
        (200, None) if body.get("status").and_then(Value::as_str) == Some("expired") => {
            bail!("The sign-in code ran out. Try again.")
        }
        _ => bail!(
            "The sign-in code didn't work ({status}: {}). Try again.",
            message(body)
        ),
    }
}

/// Links another session to the account of `token`: the launcher approves the code itself.
/// It is renewed on its own, so whoever gets it never signs the launcher out.
pub fn link_device(token: &str) -> Result<Tokens> {
    let code = request_code()?;
    // Approving is only open at the site's own address.
    let (status, body) = call(
        reqwest::Method::POST,
        &format!("{API}/rpc/device/auth/verify?unwrap"),
        Some(&json!({ "code": code.code })),
        Some(&format!("Bearer {token}")),
    )?;
    match status {
        200 => {}
        401 => return Err(SignedOut.into()),
        s if unavailable_status(s) => return Err(unavailable(s, &body)),
        _ => bail!(
            "EchoVRCE didn't approve the linked session ({status}: {}).",
            message(&body)
        ),
    }
    for _ in 0..10 {
        if let Poll::Approved(t) = poll(&code.code)? {
            return Ok(t);
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    bail!("EchoVRCE didn't hand over the linked session. Try again.")
}

// ---- signing in with a password ----

/// Pure: a Discord user ID as it is typed or pasted, or `None` when it can't be one.
pub fn discord_id(text: &str) -> Option<String> {
    let id = text.trim();
    let digits = (17..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| id.to_string())
}

/// Signs in with a Discord ID and the account's EchoVRCE password. The password is sent
/// this once and kept nowhere.
pub fn password_sign_in(discord_id: &str, password: &str) -> Result<Tokens> {
    let (status, body) = call(
        reqwest::Method::POST,
        PASSWORD_URL,
        Some(&json!({ "discord_id": discord_id, "password": password })),
        None,
    )?;
    password_answer(status, &body)
}

/// Pure: what the answer to a password sign-in means.
fn password_answer(status: u16, body: &Value) -> Result<Tokens> {
    match (status, tokens_in(body)) {
        (200, Some(t)) => Ok(t),
        (400 | 401 | 403, _) => bail!(
            "EchoVRCE didn't accept that Discord ID and password. The password is the one of your EchoVRCE account, not Discord's."
        ),
        (s, _) if unavailable_status(s) => Err(unavailable(s, body)),
        _ => bail!("EchoVRCE didn't sign you in ({status}: {}).", message(body)),
    }
}

/// A JWT's claims (its payload), `Null` when it isn't one.
pub fn jwt_claims(token: &str) -> Value {
    let Some(payload) = token.split('.').nth(1) else {
        return Value::Null;
    };
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

/// The script that signs echovrce.com in with `token` before its own scripts run. It gets
/// no refresh token: the launcher alone renews the session, since a renewal by the site
/// would end the launcher's. Each `turn` signs the site in once, so a page that dropped
/// its session can be given the same one again. With no token it only signs the site out.
pub fn site_sign_in_script(token: Option<&str>, turn: u64) -> String {
    use sha2::{Digest, Sha256};
    let js = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    let (session, set) = match token {
        Some(t) => (
            format!("{}-{turn}", hex::encode(&Sha256::digest(t.as_bytes())[..8])),
            format!("localStorage.setItem('jwt',{});", js(t)),
        ),
        None => (String::new(), String::new()),
    };
    format!(
        "(function(){{try{{if(location.origin!=={WEB:?})return;var session={session};\
         if(!session||localStorage.getItem('echovrLauncherSession')!==session){{\
         localStorage.removeItem('jwt');localStorage.removeItem('refreshToken');\
         localStorage.removeItem('authTokenExpiry');{set}\
         localStorage.setItem('echovrLauncherSession',session);}}}}catch(e){{}}}})();",
        session = js(&session),
    )
}

/// The script for the site's login page when it signs the launcher in: it starts signed
/// out (once per `turn`), and hands over the session as soon as there is one. The refresh
/// token leaves the page with it.
pub fn take_session_script(turn: u64) -> String {
    format!(
        "(function(){{if(location.origin!=={WEB:?}||window.top!==window)return;\
         var all=['jwt','refreshToken','authTokenExpiry','echovrLauncherSession'],turn='{turn}';\
         if(sessionStorage.getItem('echovrLauncherSignIn')!==turn){{\
         all.forEach(function(k){{localStorage.removeItem(k)}});\
         sessionStorage.setItem('echovrLauncherSignIn',turn);}}\
         var t=setInterval(function(){{var j=localStorage.getItem('jwt'),\
         r=localStorage.getItem('refreshToken');if(!j||!r)return;clearInterval(t);\
         localStorage.removeItem('refreshToken');\
         window.ipc.postMessage('session:'+JSON.stringify({{token:j,refresh_token:r}}));\
         }},250);}})();"
    )
}

/// The script that gives an open page of the site the renewed `token`.
pub fn site_renew_script(token: &str) -> String {
    let token = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{try{{if(location.origin==={WEB:?}&&localStorage.getItem('jwt'))\
         localStorage.setItem('jwt',{token});}}catch(e){{}}}})();"
    )
}

// ---- keeping the session ----

/// Renews the session with `refresh_token`. A code's session, the site's and a password's
/// are each renewed by a call of their own, and a token doesn't say which it is: each call
/// is tried. Only when all refuse it is signing in again the way on (`SignedOut`): a server
/// that is down or moved doesn't end the session.
pub fn refresh(refresh_token: &str) -> Result<Tokens> {
    let body = json!({ "refresh_token": refresh_token });
    let attempts = [
        (format!("{DEVICE_URL}/refresh?unwrap"), body.clone()),
        (
            format!("{API}/account/session/refresh"),
            json!({ "token": refresh_token }),
        ),
        (PASSWORD_URL.to_string(), body),
    ];
    let mut unanswered = None;
    for (url, body) in attempts {
        let answer = call(reqwest::Method::POST, &url, Some(&body), None)
            .and_then(|(status, answer)| renewal_answer(status, &answer, refresh_token));
        match answer {
            Ok(t) => return Ok(t),
            Err(e) if is_signed_out(&e) => {}
            Err(e) => {
                tracing::info!("echovrce: renewing the session: {e:#}");
                unanswered.get_or_insert(e);
            }
        }
    }
    Err(unanswered.unwrap_or_else(|| SignedOut.into()))
}

/// Pure: what the answer to a renewal with `refresh_token` means.
fn renewal_answer(status: u16, body: &Value, refresh_token: &str) -> Result<Tokens> {
    match (status, tokens_in(body)) {
        (200, Some(mut t)) => {
            // A renewal that doesn't rotate keeps the old refresh token.
            t.refresh_token
                .get_or_insert_with(|| refresh_token.to_string());
            Ok(t)
        }
        (400 | 401 | 403, _) => Err(SignedOut.into()),
        _ => Err(unavailable(status, body)),
    }
}

/// The session good for at least `MARGIN` more: `tokens` itself, or renewed (`Some`).
pub fn ensure(tokens: &Tokens) -> Result<Option<Tokens>> {
    if tokens.fresh(now()) {
        return Ok(None);
    }
    match &tokens.refresh_token {
        Some(rt) => refresh(rt).map(Some),
        // A pasted token without a refresh token lasts until it runs out.
        None if tokens.expires().is_some_and(|e| e > now()) => Ok(None),
        None => Err(SignedOut.into()),
    }
}

/// Your account, as the profile shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Account {
    /// The account's id on the game service.
    pub id: String,
    pub username: String,
    pub display_name: String,
    /// The Discord user it belongs to (`custom_id`): joins are made in its name.
    pub discord_id: String,
}

impl Account {
    /// The name to show: the display name, else the username.
    pub fn name(&self) -> &str {
        if self.display_name.is_empty() {
            &self.username
        } else {
            &self.display_name
        }
    }
}

/// Reads the account `token` belongs to; `SignedOut` when the token is refused.
pub fn account(token: &str) -> Result<Account> {
    let (status, body) = call(
        reqwest::Method::GET,
        &format!("{API}/account"),
        None,
        Some(&format!("Bearer {token}")),
    )?;
    match status {
        200 => {
            let user = body.get("user").unwrap_or(&Value::Null);
            let s = |k: &str| {
                user.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            Ok(Account {
                id: s("id"),
                username: s("username"),
                display_name: s("display_name"),
                discord_id: body
                    .get("custom_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        }
        401 => Err(SignedOut.into()),
        s if unavailable_status(s) => Err(unavailable(s, &body)),
        _ => bail!(
            "EchoVRCE didn't answer right now ({status}: {}).",
            message(&body)
        ),
    }
}

/// Renews the session if it is due, then reads the account: (renewed session, account).
/// `SignedOut` when it can't go on.
pub fn check(tokens: &Tokens) -> Result<(Option<Tokens>, Account)> {
    let renewed = ensure(tokens)?;
    let current = renewed.as_ref().unwrap_or(tokens);
    match account(&current.token) {
        // Refused although it looked valid (revoked, or the clock is off): renew once.
        Err(e) if is_signed_out(&e) && renewed.is_none() => {
            let rt = current.refresh_token.clone().ok_or(SignedOut)?;
            let again = refresh(&rt)?;
            let acc = account(&again.token)?;
            Ok((Some(again), acc))
        }
        r => r.map(|acc| (renewed, acc)),
    }
}

// ---- where the session is kept ----

pub mod store {
    //! The session between runs: the Windows Credential Manager, else (macOS, Linux) a
    //! file in the data folder only the user can read. Not the macOS Keychain: it asks for
    //! access again whenever an unsigned build changes, so at every start of a new build.

    use std::sync::{Mutex, MutexGuard};

    use super::Tokens;
    use anyhow::{Context, Result};

    /// Counts the times the session was forgotten: a save for an earlier one (a renewal
    /// still under way when you signed out) is dropped. Held while the store changes.
    static ERA: Mutex<u64> = Mutex::new(0);

    fn era_lock() -> MutexGuard<'static, u64> {
        ERA.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The session's era now, for a later [`save`].
    pub fn era() -> u64 {
        *era_lock()
    }

    #[cfg(windows)]
    const SERVICE: &str = "EchoVR Launcher";
    #[cfg(windows)]
    const ACCOUNT: &str = "echovrce-session";

    fn file() -> std::path::PathBuf {
        crate::core::paths::data_dir().join("echovrce.session.json")
    }

    #[cfg(windows)]
    fn entry() -> Option<keyring::Entry> {
        keyring::Entry::new(SERVICE, ACCOUNT)
            .map_err(|e| tracing::warn!("echovrce: credential store unavailable: {e}"))
            .ok()
    }

    /// The saved session, if there is one.
    pub fn load() -> Option<Tokens> {
        #[cfg(windows)]
        if let Some(json) = entry().and_then(|e| e.get_password().ok()) {
            return serde_json::from_str(&json).ok();
        }
        let text = std::fs::read_to_string(file()).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Keeps `tokens` for the next run, unless the session was forgotten since `era`.
    pub fn save(tokens: &Tokens, era: u64) -> Result<()> {
        let held = era_lock();
        if *held != era {
            tracing::info!("echovrce: a session that came after signing out wasn't kept");
            return Ok(());
        }
        let json = serde_json::to_string(tokens)?;
        #[cfg(windows)]
        if let Some(e) = entry() {
            match e.set_password(&json) {
                Ok(()) => {
                    let _ = std::fs::remove_file(file());
                    return Ok(());
                }
                Err(err) => tracing::warn!("echovrce: credential store refused the session: {err}"),
            }
        }
        write_private(&file(), &json)
    }

    /// Forgets the saved session (and drops saves still to come for it).
    pub fn forget() {
        let mut held = era_lock();
        *held += 1;
        #[cfg(windows)]
        if let Some(e) = entry() {
            match e.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => {}
                Err(err) => {
                    tracing::warn!("echovrce: the credential store kept the session: {err}")
                }
            }
        }
        match std::fs::remove_file(file()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("echovrce: {} stayed: {e}", file().display()),
        }
    }

    /// Writes `text` to `path` readable by its owner only, replacing it in one step.
    fn write_private(path: &std::path::Path, text: &str) -> Result<()> {
        let dir = path.parent().context("no data folder")?;
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension("tmp");
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            std::io::Write::write_all(&mut f, text.as_bytes())?;
            f.sync_all().ok();
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        #[test]
        #[cfg(unix)]
        fn the_file_is_private() {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("s.json");
            super::write_private(&p, "{}").unwrap();
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A poll that EchoVRCE doesn't answer is asked again; a refused code isn't.
    #[test]
    fn poll_answers() {
        let pending = json!({ "status": "pending" });
        assert_eq!(poll_answer(200, &pending).unwrap(), Poll::Pending);
        let expired = json!({ "status": "expired" });
        assert!(poll_answer(200, &expired)
            .unwrap_err()
            .to_string()
            .contains("ran out"));
        let approved = json!({ "token": "t", "refresh_token": "r" });
        assert!(matches!(
            poll_answer(200, &approved).unwrap(),
            Poll::Approved(_)
        ));
        for status in [502, 503, 500, 429] {
            let e = poll_answer(status, &Value::Null).unwrap_err();
            assert!(is_unavailable(&e), "{status}");
            assert_eq!(
                e.to_string(),
                format!("EchoVRCE isn't answering right now ({status})")
            );
        }
        let e = poll_answer(503, &json!({ "message": "maintenance" })).unwrap_err();
        assert_eq!(
            e.to_string(),
            "EchoVRCE isn't answering right now (503: maintenance)"
        );
        for status in [400, 404, 410] {
            let e = poll_answer(status, &json!({ "message": "expired" })).unwrap_err();
            assert!(!is_unavailable(&e), "{status}");
        }
    }

    #[test]
    fn approval_link_has_the_code() {
        assert_eq!(
            approve_url("C6N4-QX7Z"),
            "https://echovrce.com/login/device?code=C6N4QX7Z"
        );
    }

    /// Only a refused refresh token ends the session: a server that is down, or a route
    /// that isn't there (EchoVRCE's move of December 2026), keeps it.
    #[test]
    fn renewal_answers() {
        let new = json!({ "token": "t", "refresh_token": "r2" });
        let t = renewal_answer(200, &new, "r1").unwrap();
        assert_eq!(t.refresh_token.as_deref(), Some("r2"));
        let kept = renewal_answer(200, &json!({ "token": "t" }), "r1").unwrap();
        assert_eq!(kept.refresh_token.as_deref(), Some("r1"));
        for status in [401, 403] {
            let e = renewal_answer(status, &Value::Null, "r1").unwrap_err();
            assert!(is_signed_out(&e), "{status}");
        }
        for status in [404, 429, 500, 502, 503] {
            let e = renewal_answer(status, &Value::Null, "r1").unwrap_err();
            assert!(!is_signed_out(&e) && is_unavailable(&e), "{status}");
        }
        assert_eq!(
            renewal_answer(503, &json!({ "message": "maintenance" }), "r1")
                .unwrap_err()
                .to_string(),
            "EchoVRCE isn't answering right now (503: maintenance)"
        );
    }

    #[test]
    fn password_answers() {
        let ok = json!({ "token": "t", "refresh_token": "r" });
        assert_eq!(password_answer(200, &ok).unwrap().token, "t");
        let refused = password_answer(401, &Value::Null).unwrap_err();
        assert!(!is_unavailable(&refused));
        assert!(refused.to_string().contains("didn't accept"));
        assert!(is_unavailable(
            &password_answer(502, &Value::Null).unwrap_err()
        ));
    }

    #[test]
    fn reads_discord_ids() {
        assert_eq!(
            discord_id(" 100000000000000001\n").as_deref(),
            Some("100000000000000001")
        );
        for wrong in ["", "marshmallow", "12345", "<@100000000000000001>"] {
            assert_eq!(discord_id(wrong), None, "{wrong}");
        }
    }

    /// A JWT with this payload (unsigned: only the payload is read).
    fn jwt(payload: &str) -> String {
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
        format!("eyJhbGciOiJIUzI1NiJ9.{p}.c2ln")
    }

    #[test]
    fn reads_the_expiry() {
        assert_eq!(
            jwt_exp(&jwt(r#"{"exp":1790000000,"uid":"x"}"#)),
            Some(1_790_000_000)
        );
        assert_eq!(jwt_exp("not-a-jwt"), None);
        let t = Tokens {
            token: jwt(r#"{"exp":1000}"#),
            refresh_token: None,
        };
        assert!(t.fresh(1000 - 301));
        assert!(!t.fresh(1000 - 299));
    }

    /// EchoVRCE's clock comes from its answers' `Date`, and a clock that is off reads
    /// as the player would say it.
    #[test]
    fn reads_echovrces_clock() {
        assert_eq!(
            http_date("Sat, 10 Oct 2026 16:41:29 GMT"),
            Some(1_791_650_489)
        );
        assert_eq!(http_date("Sat, 10 Oct 2026 16:41:29"), None);
        assert_eq!(http_date("yesterday"), None);
        // The player's PC: 4 h ahead (EchoVRCE's clock behind it).
        assert_eq!(clock_off(-14_399).as_deref(), Some("4 h 0 min ahead"));
        assert_eq!(clock_off(600).as_deref(), Some("10 min behind"));
        assert_eq!(clock_off(-90), None);
    }

    #[test]
    fn never_prints_a_token() {
        let t = Tokens {
            token: jwt(r#"{"exp":1000}"#),
            refresh_token: Some("secret-refresh".into()),
        };
        let shown = format!("{t:?}");
        assert!(!shown.contains("secret-refresh"));
        assert!(!shown.contains("eyJ"));
    }

    #[test]
    fn reads_pasted_credentials() {
        let tok = jwt(r#"{"exp":1}"#);
        let both = |t: &str, r: &str| Some((Some(t.to_string()), Some(r.to_string())));
        assert_eq!(
            parse_pasted(&format!(r#"{{"token":"{tok}","refresh_token":"rt1"}}"#)),
            both(&tok, "rt1")
        );
        assert_eq!(
            parse_pasted(&format!("refreshToken = rt2\njwt={tok}")),
            both(&tok, "rt2")
        );
        assert_eq!(
            parse_pasted(&format!("authorization: Bearer {tok}")),
            Some((Some(tok.clone()), None))
        );
        assert_eq!(parse_pasted(&tok), Some((Some(tok.clone()), None)));
        assert_eq!(
            parse_pasted("rt-only"),
            Some((None, Some("rt-only".into())))
        );
        assert_eq!(parse_pasted(""), None);
        assert_eq!(parse_pasted("hello there friend"), None);
    }

    /// The site gets the token only, on echovrce.com only, and once per turn.
    #[test]
    fn site_script_gives_the_token_alone() {
        let s = site_sign_in_script(Some("a.b'c"), 1);
        // Values are JSON strings: quotes in them can't break out.
        assert!(s.contains(r#"localStorage.setItem('jwt',"a.b'c")"#));
        assert!(s.contains("removeItem('refreshToken')") && !s.contains("setItem('refreshToken'"));
        assert!(s.contains(r#"location.origin!=="https://echovrce.com""#));
        assert_ne!(s, site_sign_in_script(Some("a.b'c"), 2));
        let none = site_sign_in_script(None, 0);
        assert!(!none.contains("setItem('jwt'") && none.contains("removeItem('jwt')"));
        assert!(site_renew_script("x\"y").contains(r#"setItem('jwt',"x\"y")"#));
    }

    #[test]
    fn tokens_from_answers() {
        assert_eq!(
            tokens_in(&json!({"token": "a", "refresh_token": "b"})),
            Some(Tokens {
                token: "a".into(),
                refresh_token: Some("b".into())
            })
        );
        assert_eq!(tokens_in(&json!({"status": "pending"})), None);
    }

    /// The real routes are there and refuse made-up values (needs network).
    #[test]
    #[ignore = "network: asks EchoVRCE with made-up values"]
    fn live_routes_refuse_made_up_values() {
        assert!(is_signed_out(&refresh("not-a-token").unwrap_err()));
        let e = password_sign_in("100000000000000001", "not-a-password").unwrap_err();
        assert!(e.to_string().contains("didn't accept"), "{e:#}");
        assert!(is_signed_out(&account("not-a-token").unwrap_err()));
    }
}
