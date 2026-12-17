//! Network layer: YouTube Data API search, artwork, yt-dlp audio download and
//! LRCLIB lyrics.

use crate::config;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const UA: &str = "Suisho/0.1 (Arch Linux music player)";

#[derive(Clone, Debug)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub channel: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct LyricLine {
    #[serde(default)]
    pub at: Option<f64>,
    #[serde(default)]
    pub text: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Lyrics {
    #[serde(default)]
    pub lines: Vec<LyricLine>,
    #[serde(default)]
    pub synced: bool,
    #[serde(default)]
    pub _source: String,
}

// ---------------------------------------------------------------------------
// Small on-disk caches
// ---------------------------------------------------------------------------

fn cache_path(kind: &str, name: &str) -> PathBuf {
    config::cache_dir().join(kind).join(name)
}

fn read_cache(path: &Path) -> Option<Vec<u8>> {
    fs::read(path).ok().filter(|b| !b.is_empty())
}

fn write_cache(path: &Path, bytes: &[u8]) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("part");
    if fs::write(&tmp, bytes).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

fn agent() -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(25)));
    if prefers_ipv4() {
        builder = builder.ip_family(ureq::config::IpFamily::Ipv4Only);
    }
    builder.build().into()
}

fn redact_sensitive(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(i) = rest.find("key=") {
        out.push_str(&rest[..i]);
        out.push_str("key=REDACTED");
        rest = &rest[i + 4..];
        let cut = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | '>'))
            .unwrap_or(rest.len());
        rest = &rest[cut..];
    }
    out.push_str(rest);
    out
}

fn get_text(url: &str) -> Result<String> {
    let mut res = agent()
        .get(url)
        .header("User-Agent", UA)
        .header("Accept", "application/json")
        .call()
        .map_err(|e| {
            anyhow!(
                "network request failed: {}",
                redact_sensitive(&e.to_string())
            )
        })?;
    let status = res.status().as_u16();
    let body = res
        .body_mut()
        .read_to_string()
        .context("read response body")?;
    if !(200..300).contains(&status) {
        let brief = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .and_then(|m| m.as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| body.chars().take(240).collect());
        bail!("HTTP {status} — {}", redact_sensitive(&brief));
    }
    Ok(body)
}

fn get_bytes(url: &str) -> Result<Vec<u8>> {
    let mut res = agent()
        .get(url)
        .header("User-Agent", UA)
        .call()
        .map_err(|e| {
            anyhow!(
                "network request failed: {}",
                redact_sensitive(&e.to_string())
            )
        })?;
    let status = res.status().as_u16();
    let bytes = res.body_mut().read_to_vec().context("read response body")?;
    if !(200..300).contains(&status) {
        bail!("HTTP {status}");
    }
    Ok(bytes)
}

/// Same as [`get_text`] but treats any non-2xx as “not found” instead of an
/// error. LRCLIB answers 404 for a song it does not know, which is normal.
fn get_text_opt(url: &str) -> Option<String> {
    let mut res = agent()
        .get(url)
        .header("User-Agent", UA)
        .header("Accept", "application/json")
        .call()
        .ok()?;
    let status = res.status().as_u16();
    if !(200..300).contains(&status) {
        return None;
    }
    res.body_mut().read_to_string().ok()
}

// ---------------------------------------------------------------------------
// YouTube search
// ---------------------------------------------------------------------------

pub fn search(api_key: &str, query: &str) -> Result<Vec<Video>> {
    let url = format!(
        "https://www.googleapis.com/youtube/v3/search?part=snippet&type=video&videoCategoryId=10&maxResults=20&q={}&key={}",
        urlencoding::encode(query),
        urlencoding::encode(api_key),
    );
    let body = get_text(&url)?;
    let v: Value = serde_json::from_str(&body).context("parse YouTube response")?;

    if let Some(msg) = v
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
    {
        bail!("YouTube API: {msg}");
    }

    let mut out = Vec::new();
    if let Some(items) = v.get("items").and_then(|i| i.as_array()) {
        for item in items {
            let id = item
                .pointer("/id/videoId")
                .and_then(|s| s.as_str())
                .unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            let title = item
                .pointer("/snippet/title")
                .and_then(|s| s.as_str())
                .unwrap_or("Untitled")
                .to_owned();
            let channel = item
                .pointer("/snippet/channelTitle")
                .and_then(|s| s.as_str())
                .unwrap_or("YouTube")
                .to_owned();
            out.push(Video {
                id: id.to_owned(),
                title,
                channel,
            });
        }
    }
    Ok(out)
}

pub fn thumbnail_url(id: &str) -> String {
    format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")
}

/// Full artwork for the player, cached on disk after the first fetch.
pub fn fetch_art(id: &str) -> Option<Vec<u8>> {
    let path = cache_path("art", &format!("{id}.jpg"));
    if let Some(bytes) = read_cache(&path) {
        return Some(bytes);
    }
    let bytes = get_bytes(&thumbnail_url(id)).ok()?;
    write_cache(&path, &bytes);
    Some(bytes)
}

/// A small 16:9 still used for the search-result cards. `mqdefault` is much
/// lighter than `hqdefault` and has no black letterbox bars. Cached on disk so
/// repeated searches paint instantly.
pub fn fetch_thumb(id: &str) -> Option<Vec<u8>> {
    let path = cache_path("thumbs", &format!("{id}.jpg"));
    if let Some(bytes) = read_cache(&path) {
        return Some(bytes);
    }
    let bytes = get_bytes(&format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")).ok()?;
    write_cache(&path, &bytes);
    Some(bytes)
}

// ---------------------------------------------------------------------------
// yt-dlp
// ---------------------------------------------------------------------------

pub fn ytdlp_version() -> Option<String> {
    let out = Command::new("yt-dlp").arg("--version").output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        None
    }
}

static FORCE_IPV4: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Whether `host` is reachable over IPv4.
fn host_has_ipv4(host: &str) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let Ok(addrs) = (host, 443).to_socket_addrs() else {
        return false;
    };
    let addrs: Vec<_> = addrs.collect();
    let Some(v4) = addrs.iter().find(|a| a.is_ipv4()) else {
        return false;
    };
    TcpStream::connect_timeout(v4, Duration::from_secs(1)).is_ok()
}

/// Use IPv4 whenever it works. Many ISPs advertise a global IPv6 route that
/// accepts connections but stalls on Google hosts, which used to make search
/// and thumbnails take tens of seconds. IPv6 is only used when IPv4 fails.
fn prefers_ipv4() -> bool {
    *FORCE_IPV4.get_or_init(|| host_has_ipv4("www.googleapis.com") || host_has_ipv4("i.ytimg.com"))
}

/// Run the one-off IPv4 probe in the background at startup so the first
/// search does not pay for it.
pub fn warm() {
    let _ = prefers_ipv4();
}

/// A browser whose cookies made YouTube accept the request. YouTube often
/// answers anonymous extractor requests with “Sign in to confirm you're not a
/// bot”; the signed-in session in an installed browser gets past that.
static COOKIE_BROWSER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Installed browsers that may hold a YouTube login, best first.
fn browser_candidates(preferred: Option<&str>) -> Vec<String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let installed: Vec<String> = [
        (
            "firefox",
            vec![
                home.join(".mozilla/firefox"),
                home.join(".var/app/org.mozilla.firefox"),
            ],
        ),
        ("chromium", vec![home.join(".config/chromium")]),
        (
            "brave",
            vec![home.join(".config/BraveSoftware/Brave-Browser")],
        ),
        ("chrome", vec![home.join(".config/google-chrome")]),
    ]
    .into_iter()
    .filter(|(_, paths)| paths.iter().any(|p| p.exists()))
    .map(|(name, _)| name.to_owned())
    .collect();

    let mut out = Vec::with_capacity(installed.len() + 1);
    if let Some(p) = preferred {
        out.push(p.to_owned());
    }
    for name in installed {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// The authenticated visionOS client returns a playable URL without fetching
/// the watch page, the player JS or its configs first. That turns a 10+ second
/// anonymous resolve into roughly three seconds.
const FAST_CLIENT: &str = "youtube:player_client=visionos;youtube:player_skip=webpage,configs,js";

fn note_cookie_browser(browser: &str) {
    if let Ok(mut guard) = COOKIE_BROWSER.lock() {
        *guard = Some(browser.to_owned());
    }
}

/// `SUISHO_DEBUG=1` on the command line makes the resolver explain its
/// choices on stderr, which is the quickest way to see why a song is slow.
fn debug(args: std::fmt::Arguments<'_>) {
    if std::env::var_os("SUISHO_DEBUG").is_some() {
        eprintln!("suisho: {args}");
    }
}

fn resolve_audio_url(id: &str, stage: &mut dyn FnMut(&str)) -> Result<(String, f64)> {
    // Default to anonymous playback. Browser cookies are only used when the user
    // explicitly opts in via SUISHO_YTDLP_COOKIES_BROWSER.
    let explicit_browser = std::env::var("SUISHO_YTDLP_COOKIES_BROWSER")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let preferred = COOKIE_BROWSER.lock().ok().and_then(|guard| guard.clone());
    let browsers = explicit_browser
        .as_ref()
        .map(|b| vec![b.clone()])
        .unwrap_or_else(|| {
            browser_candidates(preferred.as_deref())
                .into_iter()
                .take(0)
                .collect()
        });

    let started = std::time::Instant::now();
    match resolve_audio_url_with(id, None, None) {
        Ok(v) => {
            debug(format_args!(
                "{id}: anonymous resolve in {:?}",
                started.elapsed()
            ));
            Ok(v)
        }
        Err(anonymous) => {
            if let Some(browser) = explicit_browser.as_deref() {
                stage("signin");
                let started = std::time::Instant::now();
                match resolve_audio_url_with(id, Some(browser), Some(FAST_CLIENT)) {
                    Ok(v) => {
                        note_cookie_browser(browser);
                        debug(format_args!(
                            "{id}: fast resolve via {browser} in {:?}",
                            started.elapsed()
                        ));
                        return Ok(v);
                    }
                    Err(e) => debug(format_args!(
                        "{id}: fast resolve via {browser} failed in {:?}: {e:#}",
                        started.elapsed()
                    )),
                }
                for browser in browser_candidates(Some(browser)) {
                    stage("signin");
                    if let Ok(v) = resolve_audio_url_with(id, Some(&browser), None) {
                        note_cookie_browser(&browser);
                        debug(format_args!(
                            "{id}: classic resolve via {browser} in {:?}",
                            started.elapsed()
                        ));
                        return Ok(v);
                    }
                }
            }
            let _ = browsers;
            Err(anonymous).context(
                "YouTube refused the download. If you want Suisho to use a browser session, restart it with SUISHO_YTDLP_COOKIES_BROWSER=firefox (or chrome/brave/chromium) after signing in to YouTube in that browser.",
            )
        }
    }
}

struct ResolvedAudio {
    url: String,
    duration: f64,
    at: std::time::Instant,
}

/// A direct CDN URL stays valid for hours. Reusing it makes an encore,
/// Previous/Next and repeat-one start without another resolver run.
const RESOLVED_TTL: Duration = Duration::from_secs(15 * 60);

/// Resolved URLs are also written to `~/.cache/suisho/resolved.json`, so
/// reopening the app on the last song skips the 3–5 s yt-dlp run entirely.
/// The URL itself already carries its own expiry, which is checked on use.
const SAVED_TTL: u64 = 3 * 60 * 60;

#[derive(Clone, Serialize, Deserialize)]
struct SavedResolve {
    url: String,
    #[serde(default)]
    duration: f64,
    /// Unix time (seconds) when the URL was resolved.
    at: u64,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn resolved_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, ResolvedAudio>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, ResolvedAudio>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn saved_resolves() -> &'static std::sync::Mutex<std::collections::HashMap<String, SavedResolve>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, SavedResolve>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let text = fs::read_to_string(config::cache_dir().join("resolved.json")).ok();
        let map = text
            .and_then(|t| {
                serde_json::from_str::<std::collections::HashMap<String, SavedResolve>>(&t).ok()
            })
            .unwrap_or_default();
        std::sync::Mutex::new(map)
    })
}

fn save_resolves(map: &std::collections::HashMap<String, SavedResolve>) {
    if let Ok(bytes) = serde_json::to_vec(map) {
        write_cache(&config::cache_dir().join("resolved.json"), &bytes);
    }
}

/// True when the URL's own `expire=` timestamp is already (nearly) reached.
fn url_expired(url: &str) -> bool {
    let now = unix_now();
    url.split(['?', '&'])
        .find_map(|part| part.strip_prefix("expire="))
        .and_then(|value| value.parse::<u64>().ok())
        .map(|expire| expire <= now + 120)
        .unwrap_or(false)
}

fn remember_resolved(id: &str, url: String, duration: f64) {
    if let Ok(mut cache) = resolved_cache().lock() {
        cache.insert(
            id.to_owned(),
            ResolvedAudio {
                url: url.clone(),
                duration,
                at: std::time::Instant::now(),
            },
        );
    }
    let now = unix_now();
    if let Ok(mut saved) = saved_resolves().lock() {
        saved.retain(|_, entry| now.saturating_sub(entry.at) < SAVED_TTL);
        saved.insert(
            id.to_owned(),
            SavedResolve {
                url,
                duration,
                at: now,
            },
        );
        save_resolves(&saved);
    }
}

fn saved_resolve(id: &str) -> Option<(String, f64)> {
    let now = unix_now();
    let mut saved = saved_resolves().lock().ok()?;
    let hit = saved.get(id)?.clone();
    if now.saturating_sub(hit.at) > SAVED_TTL || url_expired(&hit.url) {
        saved.remove(id);
        save_resolves(&saved);
        return None;
    }
    Some((hit.url, hit.duration))
}

/// Drop a cached direct URL after the CDN rejected it.
pub fn forget_resolved(id: &str) {
    if let Ok(mut cache) = resolved_cache().lock() {
        cache.remove(id);
    }
    if let Ok(mut saved) = saved_resolves().lock() {
        if saved.remove(id).is_some() {
            save_resolves(&saved);
        }
    }
}

fn resolve_cached(id: &str, stage: &mut dyn FnMut(&str)) -> Result<(String, f64)> {
    if let Ok(cache) = resolved_cache().lock() {
        if let Some(hit) = cache.get(id) {
            if hit.at.elapsed() < RESOLVED_TTL {
                debug(format_args!(
                    "{id}: reusing resolved URL from {:?} ago",
                    hit.at.elapsed()
                ));
                return Ok((hit.url.clone(), hit.duration));
            }
        }
    }
    if let Some((url, duration)) = saved_resolve(id) {
        debug(format_args!("{id}: reusing saved CDN URL"));
        remember_resolved(id, url.clone(), duration);
        return Ok((url, duration));
    }
    let started = std::time::Instant::now();
    let (url, duration) = resolve_audio_url(id, stage)?;
    debug(format_args!("{id}: resolved in {:?}", started.elapsed()));
    remember_resolved(id, url.clone(), duration);
    Ok((url, duration))
}

/// yt-dlp prints a long stderr full of URLs; keep the useful last line.
fn ytdlp_error(stderr: &str) -> String {
    let line = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .last()
        .unwrap_or("yt-dlp failed");
    let line = line.strip_prefix("ERROR: ").unwrap_or(line);
    let line = if let Some(rest) = line.strip_prefix('[') {
        rest.split_once(": ").map(|(_, msg)| msg).unwrap_or(line)
    } else {
        line
    };
    let mut short: String = line.chars().take(180).collect();
    if short.chars().count() < line.chars().count() {
        short.push('…');
    }
    short
}

/// Resolve a direct audio URL and duration via yt-dlp (no download).
fn resolve_audio_url_with(
    id: &str,
    cookies: Option<&str>,
    extractor_args: Option<&str>,
) -> Result<(String, f64)> {
    let url = format!("https://www.youtube.com/watch?v={id}");
    let mut cmd = Command::new("yt-dlp");
    if prefers_ipv4() {
        cmd.arg("--force-ipv4");
    }
    cmd.args([
        "--no-playlist",
        "--no-warnings",
        "--socket-timeout",
        "20",
        "-f",
        "140/bestaudio[ext=m4a]/bestaudio",
        "-g",
        "--print",
        "duration:%(duration)s",
    ]);
    if let Some(args) = extractor_args {
        cmd.args(["--extractor-args", args]);
    }
    if let Some(browser) = cookies {
        cmd.args(["--cookies-from-browser", browser]);
    }
    let result = cmd.arg(&url).output();

    let result = match result {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "yt-dlp is not installed. Install it with `sudo pacman -S yt-dlp` (and `ffmpeg`), then try again."
            )
        }
        Err(e) => return Err(e).context("run yt-dlp"),
    };
    if !result.status.success() {
        let err = String::from_utf8_lossy(&result.stderr);
        bail!("yt-dlp failed: {}", ytdlp_error(&err));
    }
    let stdout = String::from_utf8_lossy(&result.stdout);
    let mut direct = None;
    let mut duration = 0.0f64;
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(d) = line.strip_prefix("duration:") {
            duration = d.parse().unwrap_or(0.0);
        } else if line.starts_with("http://") || line.starts_with("https://") {
            direct = Some(line.to_owned());
        }
    }
    let direct = direct.ok_or_else(|| anyhow!("yt-dlp did not return an audio URL"))?;
    Ok((direct, duration))
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.trim();
    let value = value
        .get(..6)
        .filter(|u| u.eq_ignore_ascii_case("bytes "))
        .and_then(|_| value.get(6..))?;
    let (range, total) = value.split_once('/')?;
    let total = total.trim().parse::<u64>().ok()?;
    let (start, end) = range.split_once('-')?;
    let start = start.trim().parse::<u64>().ok()?;
    let end = end.trim().parse::<u64>().ok()?;
    if end < start || total == 0 || end >= total {
        return None;
    }
    Some((start, end, total))
}

/// Download `url` to `out`, reporting (downloaded_bytes, total_bytes).
fn download_url_to_file<F>(url: &str, out: &Path, mut progress: F) -> Result<()>
where
    F: FnMut(u64, u64),
{
    let mut res = agent()
        .get(url)
        .header("User-Agent", UA)
        // Ask for the whole file as an explicit byte range. YouTube's CDN
        // throttles a plain GET to a crawl on some connections (the same file
        // took minutes instead of seconds), while the range answer streams at
        // full speed. 206 is handled like 200 below.
        .header("Range", "bytes=0-")
        .call()
        .with_context(|| "download audio stream")?;
    // A server may answer `bytes=0-` with a range whose total is unknown
    // (`bytes 0-N/*`). We cannot validate or publish a whole file from that
    // response, and the same Range request would be rejected again on retry.
    // A plain GET returns a whole-file 200 with Content-Length that can be
    // checked below, so use it for this fallback.
    if res.status().as_u16() == 206
        && res
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .is_none()
    {
        res = agent()
            .get(url)
            .header("User-Agent", UA)
            .call()
            .with_context(|| "download audio stream without Range")?;
    }
    let status = res.status().as_u16();
    let (expected_total, expected_len): (u64, Option<u64>) = match status {
        200 => {
            let total = res
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            (total, (total > 0).then_some(total))
        }
        206 => {
            let cr = res
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .ok_or_else(|| anyhow!("audio download returned an invalid Content-Range"))?;
            let (start, end, total) = cr;
            if start != 0 || end + 1 != total {
                bail!(
                    "audio download returned a partial range; refusing to publish incomplete file"
                );
            }
            (total, Some(total))
        }
        _ => bail!("audio download failed (HTTP {status})"),
    };

    let tmp = out.with_extension("m4a.part");
    let mut file = fs::File::create(&tmp).context("create audio file")?;
    let mut reader = res.body_mut().as_reader();
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    loop {
        let n = std::io::Read::read(&mut reader, &mut buf).context("read audio stream")?;
        if n == 0 {
            break;
        }
        if let Some(limit) = expected_len {
            if downloaded + n as u64 > limit {
                let _ = fs::remove_file(&tmp);
                bail!("audio download exceeded expected size");
            }
        }
        std::io::Write::write_all(&mut file, &buf[..n]).context("write audio file")?;
        downloaded += n as u64;
        progress(downloaded, expected_total);
    }
    std::io::Write::flush(&mut file).ok();
    drop(file);
    if let Some(limit) = expected_len {
        if downloaded != limit {
            let _ = fs::remove_file(&tmp);
            bail!("audio download incomplete ({downloaded}/{limit} bytes)");
        }
    }
    fs::rename(&tmp, out).context("finalize audio file")?;
    Ok(())
}

/// Download (or reuse cached) best audio for `id`, returning path and duration.
/// `progress` receives (downloaded_bytes, total_bytes, stage).
pub fn download_audio<F>(
    cache: &Path,
    id: &str,
    duration_hint: f64,
    mut progress: F,
) -> Result<(PathBuf, f64)>
where
    F: FnMut(u64, u64, &str),
{
    fs::create_dir_all(cache).context("create cache directory")?;
    let out = cache.join(format!("{id}.m4a"));

    if out.exists() {
        let len = fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        if len > 64 * 1024 {
            progress(len, len, "cached");
            return Ok((out, duration_hint));
        }
        let _ = fs::remove_file(&out);
    }

    progress(0, 0, "resolving");
    let mut stage = |name: &str| progress(0, 0, name);
    let (direct_url, duration) = resolve_cached(id, &mut stage)?;
    let duration = if duration > 0.0 {
        duration
    } else {
        duration_hint
    };

    progress(0, 0, "downloading");
    download_url_to_file(&direct_url, &out, |done, total| {
        progress(done, total, "downloading");
    })?;

    if !out.exists() {
        bail!("Audio download did not produce a file.");
    }
    Ok((out, duration))
}

// ---------------------------------------------------------------------------
// Direct streaming: read the CDN through byte ranges, never write a file
// ---------------------------------------------------------------------------

/// Buffered before the decoder is handed to the player. Small enough to start
/// fast, large enough that the mp4 header and first packets are already here.
const STREAM_START: usize = 96 * 1024;

/// Bytes fetched from the start of each fragment while indexing. A `moof` box
/// is a couple of kilobytes; this covers it without pulling any audio.
const MOOF_PREFIX: u64 = 4 * 1024;

/// Never hold more than this much audio in memory. A song is a few megabytes;
/// only very long videos reach the cap, and then the oldest bytes are dropped.
const MAX_BUFFER: u64 = 24 * 1024 * 1024;
const KEEP_BEHIND: u64 = 2 * 1024 * 1024;
/// One budget for recovering a stalled stream. The reader and the reconnect
/// worker share it so one cannot give up while the other still has a retry
/// left; making progress clears it and starts a fresh window on the next stall.
const RECOVERY_BUDGET: Duration = Duration::from_secs(40);

struct StreamBuf {
    /// Absolute byte offset of `bytes[0]` in the remote file.
    base: u64,
    bytes: Vec<u8>,
    /// Highest absolute end offset actually received (not a seek target).
    received_end: u64,
    total: u64,
    /// True when `total` came from the server (Content-Range/Content-Length),
    /// not from bytes observed so far.
    total_known: bool,
    complete: bool,
    error: Option<String>,
    /// Deadline shared by the reader and the worker for the current stall.
    recover_until: Option<std::time::Instant>,
}

/// A short run of bytes cached outside the sequential window, currently the
/// `moof` header at the start of each fragment.
struct SparseBlock {
    start: u64,
    data: Vec<u8>,
}

struct StreamState {
    /// Video id, for `SUISHO_DEBUG` logs only.
    id: String,
    buf: std::sync::Mutex<StreamBuf>,
    cv: std::sync::Condvar,
    url: String,
    /// Absolute offset of a pending jump, or u64::MAX when none is queued.
    seek_to: std::sync::atomic::AtomicU64,
    /// Where the decoder is reading right now; lets the worker keep a little
    /// history behind it and drop older bytes when the buffer reaches the cap.
    read_pos: std::sync::atomic::AtomicU64,
    /// Fragment headers fetched ahead of time (see `prefetch_moofs`).
    sparse: std::sync::Mutex<Vec<SparseBlock>>,
    /// Byte offset of every fragment start, from the `sidx` box.
    moof_starts: std::sync::Mutex<Vec<u64>>,
    stop: std::sync::atomic::AtomicBool,
}

impl StreamState {
    fn take_seek(&self) -> Option<u64> {
        match self
            .seek_to
            .swap(u64::MAX, std::sync::atomic::Ordering::SeqCst)
        {
            u64::MAX => None,
            at => Some(at),
        }
    }

    fn clear_at(&self, at: u64) {
        let mut b = self.buf.lock().unwrap();
        b.base = at;
        b.bytes.clear();
        b.complete = false;
        b.error = None;
        // A seek is a fresh start: any recovery budget from the old position
        // no longer applies to the new one.
        b.recover_until = None;
        self.cv.notify_all();
    }

    /// true while the shared recovery budget still has time. The first caller
    /// starts the clock; both sides see the same deadline.
    fn recovery_alive(&self) -> bool {
        let mut b = self.buf.lock().unwrap();
        let now = std::time::Instant::now();
        let deadline = *b.recover_until.get_or_insert_with(|| now + RECOVERY_BUDGET);
        now < deadline
    }

    /// Bytes arrived or progress was made: clear the budget so the next stall
    /// gets a fresh window. Callers that publish bytes should clear under the
    /// same buffer lock as the append and notify after both.
    fn recovered(&self) {
        let mut b = self.buf.lock().unwrap();
        b.recover_until = None;
    }

    fn request_seek(&self, at: u64) {
        self.seek_to.store(at, std::sync::atomic::Ordering::SeqCst);
        self.cv.notify_all();
    }

    fn fail(&self, msg: String) {
        let mut b = self.buf.lock().unwrap();
        b.error = Some(msg);
        self.cv.notify_all();
    }

    fn add_sparse(&self, start: u64, data: Vec<u8>) {
        let end = start + data.len() as u64;
        let mut blocks = self.sparse.lock().unwrap();
        let at = blocks.partition_point(|b| b.start < start);
        blocks.insert(at, SparseBlock { start, data });
        drop(blocks);
        if let Ok(mut b) = self.buf.lock() {
            if end > b.received_end {
                b.received_end = end;
            }
        }
        self.cv.notify_all();
    }

    /// Serve bytes from the fragment-header cache, if `pos` falls in one.
    fn sparse_read(&self, pos: u64, out: &mut [u8]) -> Option<usize> {
        let blocks = self.sparse.lock().unwrap();
        let at = blocks.partition_point(|b| b.start <= pos);
        let block = blocks.get(at.checked_sub(1)?)?;
        let off = (pos - block.start) as usize;
        if off >= block.data.len() {
            return None;
        }
        let n = (block.data.len() - off).min(out.len());
        out[..n].copy_from_slice(&block.data[off..off + n]);
        Some(n)
    }

    fn sparse_covers(&self, pos: u64) -> bool {
        let blocks = self.sparse.lock().unwrap();
        let at = blocks.partition_point(|b| b.start <= pos);
        blocks
            .get(at.wrapping_sub(1))
            .is_some_and(|b| pos - b.start < b.data.len() as u64)
    }

    fn is_fragment_start(&self, pos: u64) -> bool {
        self.moof_starts
            .lock()
            .map(|starts| starts.binary_search(&pos).is_ok())
            .unwrap_or(false)
    }

    fn set_fragment_starts(&self, starts: Vec<u64>) {
        if let Ok(mut slot) = self.moof_starts.lock() {
            *slot = starts;
        }
    }
}

/// Read the `sidx` box: for each `moof`+`mdat` fragment it lists the byte size,
/// which is enough to know where every fragment starts. YouTube's m4a streams
/// are fragmented MP4, and the ISO reader seeks by walking these fragments one
/// by one — about ten seconds of audio each.
fn parse_sidx(bytes: &[u8]) -> Option<(Vec<u64>, Vec<u64>)> {
    let mut off = 0usize;
    loop {
        let head = bytes.get(off..off + 8)?;
        let size32 = u32::from_be_bytes(head[..4].try_into().ok()?);
        let kind = &head[4..8];
        let (size, header) = if size32 == 1 {
            let big = bytes.get(off + 8..off + 16)?;
            (u64::from_be_bytes(big.try_into().ok()?), 16u64)
        } else if size32 == 0 {
            return None;
        } else {
            (size32 as u64, 8u64)
        };
        if size < header {
            return None;
        }
        let end = off as u64 + size;
        if kind == b"sidx" {
            let body = bytes.get(off + header as usize..end as usize)?;
            let version = *body.first()?;
            let mut p = 4usize; // version + flags
            p += 4; // reference_ID
            p += 4; // timescale
            let first_offset = if version == 0 {
                let v = u32::from_be_bytes(body.get(p..p + 4)?.try_into().ok()?);
                p += 4;
                v as u64
            } else {
                let v = u64::from_be_bytes(body.get(p..p + 8)?.try_into().ok()?);
                p += 8;
                v
            };
            p += 2; // reserved
            let count = u16::from_be_bytes(body.get(p..p + 2)?.try_into().ok()?) as usize;
            p += 2;
            if count == 0 || count > 50_000 {
                return None;
            }
            let mut starts = Vec::with_capacity(count);
            let mut sizes = Vec::with_capacity(count);
            let mut cursor = end + first_offset;
            for _ in 0..count {
                let word = u32::from_be_bytes(body.get(p..p + 4)?.try_into().ok()?);
                let len = (word & 0x7fff_ffff) as u64;
                p += 12; // 31-bit size, 32-bit duration, SAP word
                if len == 0 {
                    return None;
                }
                starts.push(cursor);
                sizes.push(len);
                cursor += len;
            }
            return Some((starts, sizes));
        }
        if kind == b"mdat" || kind == b"moof" {
            return None;
        }
        off = end as usize;
        if off >= bytes.len() {
            return None;
        }
    }
}

/// Fetch each fragment's `moof` header in the background. A seek in a
/// fragmented mp4 walks these headers while skipping the audio between them;
/// with the headers in memory the walk never touches the network.
fn prefetch_moofs(state: std::sync::Arc<StreamState>, starts: Vec<u64>, sizes: Vec<u64>) {
    use std::io::Read;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let next = Arc::new(AtomicUsize::new(0));
    let workers = 6usize.min(starts.len());
    let started = std::time::Instant::now();
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let state = Arc::clone(&state);
        let starts = Arc::new(starts.clone());
        let sizes = Arc::new(sizes.clone());
        let next = Arc::clone(&next);
        handles.push(std::thread::spawn(move || {
            let agent = stream_agent();
            loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= starts.len() || state.stop.load(Ordering::SeqCst) {
                    break;
                }
                let start = starts[i];
                if state.sparse_covers(start) {
                    continue;
                }
                let len = sizes[i].min(MOOF_PREFIX);
                let res = agent
                    .get(&state.url)
                    .header("User-Agent", UA)
                    .header("Range", format!("bytes={start}-{}", start + len - 1))
                    .call();
                let Ok(res) = res else { continue };
                if res.status().as_u16() != 206 {
                    continue;
                }
                let cr = res
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range);
                let Some((cr_start, cr_end, _total)) = cr else {
                    continue;
                };
                let expected_end = start + len - 1;
                if cr_start != start || cr_end < start || cr_end > expected_end {
                    continue;
                }
                let expected_len = (cr_end - cr_start + 1) as usize;
                let mut data = Vec::with_capacity(expected_len);
                let mut body = res.into_body().into_reader().take(expected_len as u64);
                if std::io::Read::read_to_end(&mut body, &mut data).is_err()
                    || data.len() != expected_len
                {
                    continue;
                }
                state.add_sparse(start, data);
            }
        }));
    }
    for handle in handles {
        let _ = handle.join();
    }
    debug(format_args!(
        "{}: indexed {} fragments in {:?}",
        state.id,
        starts.len(),
        started.elapsed()
    ));
}

/// Shared handle for observing stream failures from the UI/player side.
#[derive(Clone)]
pub struct StreamErrorHandle(std::sync::Arc<StreamState>);

impl StreamErrorHandle {
    pub fn error(&self) -> Option<String> {
        self.0.buf.lock().ok().and_then(|b| b.error.clone())
    }
}

/// A seekable `Read` over a YouTube CDN URL. A background thread fills an
/// in-memory window with `Range` requests, so playback starts after the first
/// chunk instead of waiting for a whole file download.
pub struct HttpStream {
    state: std::sync::Arc<StreamState>,
    pos: u64,
    total: u64,
}

impl HttpStream {
    pub fn error_handle(&self) -> StreamErrorHandle {
        StreamErrorHandle(std::sync::Arc::clone(&self.state))
    }
}

fn stream_agent() -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(None)
        .timeout_per_read(Some(Duration::from_secs(20)));
    if prefers_ipv4() {
        builder = builder.ip_family(ureq::config::IpFamily::Ipv4Only);
    }
    builder.build().into()
}

/// A parsed `Content-Range: bytes start-end/total` header. The total is `None`
/// when the server sent `*`, and `None` for the whole header when it is invalid.
#[derive(Clone, Copy)]
struct StreamRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_stream_range(value: &str) -> Option<StreamRange> {
    let value = value.trim();
    let rest = value
        .get(..6)
        .filter(|u| u.eq_ignore_ascii_case("bytes "))
        .and_then(|_| value.get(6..))?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    // A declared end outside the declared file size is malformed; never let it
    // become an EOF boundary.
    if let Some(total) = total {
        if total == 0 || end >= total {
            return None;
        }
    }
    Some(StreamRange { start, end, total })
}

fn parse_unsatisfied_range_total(value: &str) -> Option<Option<u64>> {
    let value = value.trim();
    let rest = value
        .get(..6)
        .filter(|u| u.eq_ignore_ascii_case("bytes "))
        .and_then(|_| value.get(6..))?;
    let rest = rest.trim().strip_prefix("*/")?.trim();
    match rest {
        "*" => Some(None),
        t => Some(Some(t.parse::<u64>().ok()?)),
    }
}

fn prefetch(state: std::sync::Arc<StreamState>) {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    // A CDN may close a length-delimited body mid-response. ureq reports that
    // as a read error even though the bytes already buffered give us an exact
    // offset to resume from. Retry, but stop after this many attempts that
    // make no progress at all.
    const MAX_STALLED_RETRIES: u32 = 3;
    let mut pos: u64 = 0;
    let mut stalled_retries: u32 = 0;

    let terminal_error =
        |state: &StreamState, pos: &mut u64, stalled_retries: &mut u32, msg: String| -> bool {
            // A newer seek supersedes an old request's terminal failure.
            if let Some(at) = state.take_seek() {
                state.clear_at(at);
                *pos = at;
                *stalled_retries = 0;
                return false;
            }
            // Commit the error only if no seek wins admission at the same time.
            let mut b = state.buf.lock().unwrap();
            if let Some(at) = match state
                .seek_to
                .swap(u64::MAX, std::sync::atomic::Ordering::SeqCst)
            {
                u64::MAX => None,
                at => Some(at),
            } {
                b.base = at;
                b.bytes.clear();
                b.complete = false;
                b.error = None;
                b.recover_until = None;
                state.cv.notify_all();
                *pos = at;
                *stalled_retries = 0;
                return false;
            }
            b.error = Some(msg);
            state.cv.notify_all();
            true
        };
    while !state.stop.load(Ordering::SeqCst) {
        if let Some(at) = state.take_seek() {
            state.clear_at(at);
            pos = at;
            stalled_retries = 0;
        }
        let request_started = std::time::Instant::now();
        debug(format_args!("{}: GET range from {pos}", state.id));
        let res = stream_agent()
            .get(&state.url)
            .header("User-Agent", UA)
            .header("Range", format!("bytes={pos}-"))
            .call();
        let res = match res {
            Ok(r) => r,
            Err(e) => {
                // A reconnect while resuming can fail before headers arrive.
                // Give it the same bounded retry as a dropped body, keeping
                // the offset and the bytes already buffered. Invalid range
                // responses are rejected below, never retried as transport.
                if pos == 0 || stalled_retries >= MAX_STALLED_RETRIES || !state.recovery_alive() {
                    if terminal_error(
                        &state,
                        &mut pos,
                        &mut stalled_retries,
                        format!("stream request failed: {e}"),
                    ) {
                        return;
                    }
                    continue;
                }
                stalled_retries += 1;
                debug(format_args!(
                    "{}: reconnect from {pos} failed ({e}), retrying",
                    state.id
                ));
                let paused = std::time::Instant::now();
                while paused.elapsed() < Duration::from_millis(100 * u64::from(stalled_retries)) {
                    if state.stop.load(Ordering::SeqCst)
                        || state.seek_to.load(Ordering::SeqCst) != u64::MAX
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                continue;
            }
        };
        let status = res.status().as_u16();
        if status == 416 && pos > 0 {
            let unsat_total = res
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_unsatisfied_range_total)
                .flatten();
            let mut b = state.buf.lock().unwrap();
            if let Some(ut) = unsat_total {
                if b.total_known && b.total != ut {
                    drop(b);
                    if terminal_error(
                        &state,
                        &mut pos,
                        &mut stalled_retries,
                        "the audio server reported conflicting content lengths".to_owned(),
                    ) {
                        return;
                    }
                    continue;
                }
                if !b.total_known {
                    // A 416's total must not be smaller than bytes already
                    // received: `byte_len()` would then report a length the
                    // reader can exceed, and a valid buffered prefix would look
                    // like it was past EOF. An equal total legitimately means
                    // we are exactly at the end.
                    let observed = b.received_end;
                    if ut < observed {
                        drop(b);
                        if terminal_error(
                            &state,
                            &mut pos,
                            &mut stalled_retries,
                            "the audio server reported a total smaller than bytes received"
                                .to_owned(),
                        ) {
                            return;
                        }
                        continue;
                    }
                    b.total = ut;
                    b.total_known = true;
                }
            }
            // Only a validated total proves a 416 means EOF. A bare 416 with
            // no numeric Content-Range rejects this offset but says nothing
            // about the file length; reporting clean EOF there would hide a
            // truncated stream as a successfully finished track.
            let at_end = b.total_known && pos >= b.total;
            if at_end {
                b.complete = true;
                state.cv.notify_all();
                drop(b);
                loop {
                    if state.stop.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(at) = state.take_seek() {
                        state.clear_at(at);
                        pos = at;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
                continue;
            }
            drop(b);
            if terminal_error(
                &state,
                &mut pos,
                &mut stalled_retries,
                format!("audio stream failed (HTTP {status})"),
            ) {
                return;
            }
            continue;
        }
        if !(200..300).contains(&status) {
            if terminal_error(
                &state,
                &mut pos,
                &mut stalled_retries,
                format!("audio stream failed (HTTP {status})"),
            ) {
                return;
            }
            continue;
        }
        if status == 200 && pos > 0 {
            if terminal_error(
                &state,
                &mut pos,
                &mut stalled_retries,
                "the audio server ignored a range request".to_owned(),
            ) {
                return;
            }
            continue;
        }
        // A partial (206) response's Content-Length is only this range, not the
        // whole file; the authoritative total comes from Content-Range. Only a
        // whole-file (200) response may use Content-Length as the total. The
        // range is validated against the offset we asked for, so a malformed or
        // unrelated header can never become an EOF boundary. Only 206 responses
        // carry a range body/total; ignore Content-Range on a 200.
        let content_range = if status == 206 {
            res.headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(parse_stream_range)
                .filter(|r| r.start == pos)
        } else {
            None
        };
        // A 206 for another offset would be appended at the wrong position;
        // refuse it rather than feeding the decoder mismatched bytes.
        if status == 206 && content_range.is_none() {
            if terminal_error(
                &state,
                &mut pos,
                &mut stalled_retries,
                "the audio server returned a mismatched range".to_owned(),
            ) {
                return;
            }
            continue;
        }
        let range_total = content_range.and_then(|r| r.total);
        let declared_end = content_range.map(|r| r.end);
        let total = if status == 200 {
            res.headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
        } else {
            range_total.unwrap_or(0)
        };
        debug(format_args!(
            "{}: range response {status} after {:?}, total {total}",
            state.id,
            request_started.elapsed()
        ));
        {
            let mut b = state.buf.lock().unwrap();
            // A resumed range may use `*` for its total, but it still must not
            // reach past a length the server already stated for this stream.
            if b.total_known {
                if let Some(end) = declared_end {
                    if end >= b.total {
                        drop(b);
                        if terminal_error(
                            &state,
                            &mut pos,
                            &mut stalled_retries,
                            "the audio server returned a range past the known length".to_owned(),
                        ) {
                            return;
                        }
                        continue;
                    }
                }
            }
            // A validated Content-Range total is authoritative and may replace
            // a prefix length inferred from an earlier unknown-length response.
            if let Some(rt) = range_total {
                if b.total_known && b.total != rt {
                    drop(b);
                    if terminal_error(
                        &state,
                        &mut pos,
                        &mut stalled_retries,
                        "the audio server reported conflicting content lengths".to_owned(),
                    ) {
                        return;
                    }
                    continue;
                }
                b.total = rt;
                b.total_known = true;
            } else if total > 0 {
                // A whole-file 200 can restart a stream whose length is
                // already known (e.g. a seek back to byte zero). A conflicting
                // Content-Length must be rejected, not left in place: reading
                // would hit the old total and report a premature EOF.
                if b.total_known && b.total != total {
                    drop(b);
                    if terminal_error(
                        &state,
                        &mut pos,
                        &mut stalled_retries,
                        "the audio server reported conflicting content lengths".to_owned(),
                    ) {
                        return;
                    }
                    continue;
                }
                b.total = total;
                b.total_known = true;
            }
            state.cv.notify_all();
        }

        let mut reader = res.into_body().into_reader();
        let mut chunk = vec![0u8; 64 * 1024];
        let mut read_any = false;
        loop {
            if state.stop.load(Ordering::SeqCst) {
                return;
            }
            if let Some(at) = state.take_seek() {
                state.clear_at(at);
                pos = at;
                stalled_retries = 0;
                break;
            }
            match reader.read(&mut chunk) {
                Ok(0) => {
                    // A 206 body may stop before the range it declared. That is
                    // not the end of the file: continue from where it stopped.
                    let known_total = {
                        let b = state.buf.lock().unwrap();
                        if b.total_known {
                            Some(b.total)
                        } else {
                            None
                        }
                    };
                    // A body may end before both its declared range and the
                    // file boundary. Fetch the rest instead of reporting EOF.
                    let range_incomplete =
                        matches!(status, 206) && declared_end.is_some_and(|end| pos <= end);
                    let file_incomplete = known_total.is_some_and(|total| pos < total);
                    // An unknown-total 206 that fully consumed its declared range
                    // may still have more bytes past that range.
                    let range_exhausted_unknown = matches!(status, 206)
                        && known_total.is_none()
                        && declared_end.is_some_and(|end| pos > end);
                    if range_incomplete || file_incomplete || range_exhausted_unknown {
                        if !read_any {
                            if terminal_error(
                                &state,
                                &mut pos,
                                &mut stalled_retries,
                                "the audio server returned an empty range response".to_owned(),
                            ) {
                                return;
                            }
                            break;
                        }
                        stalled_retries = 0;
                        state.recovered();
                        debug(format_args!(
                            "{}: range body ended early at {pos}, requesting the rest",
                            state.id
                        ));
                        break;
                    }
                    {
                        let mut b = state.buf.lock().unwrap();
                        b.complete = true;
                        // Only a whole-file response justifies inferring a
                        // length from what arrived; a partial response with an
                        // unknown total must stay unknown.
                        if status == 200 && !b.total_known {
                            b.total = pos;
                            b.total_known = true;
                        }
                        state.cv.notify_all();
                    }
                    // Hold the finished window until the app seeks or drops us.
                    loop {
                        if state.stop.load(Ordering::SeqCst) {
                            return;
                        }
                        if let Some(at) = state.take_seek() {
                            state.clear_at(at);
                            pos = at;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    break;
                }
                Ok(n) => {
                    if let Some(end) = declared_end {
                        if pos + n as u64 > end.saturating_add(1) {
                            if terminal_error(
                                &state,
                                &mut pos,
                                &mut stalled_retries,
                                "the audio server sent bytes beyond the declared range".to_owned(),
                            ) {
                                return;
                            }
                            break;
                        }
                    }
                    let known_total = {
                        let b = state.buf.lock().unwrap();
                        b.total_known.then_some(b.total)
                    };
                    if let Some(total) = known_total {
                        if pos + n as u64 > total {
                            if terminal_error(
                                &state,
                                &mut pos,
                                &mut stalled_retries,
                                "the audio server sent bytes beyond the known file length"
                                    .to_owned(),
                            ) {
                                return;
                            }
                            break;
                        }
                    }
                    if !read_any {
                        read_any = true;
                        debug(format_args!(
                            "{}: first {n} bytes from {pos} after {:?}",
                            state.id,
                            request_started.elapsed()
                        ));
                    }
                    stalled_retries = 0;
                    let mut b = state.buf.lock().unwrap();
                    // Clear the recovery deadline under the same lock as the
                    // append and notify after both, so a woken reader cannot
                    // start a new deadline before these bytes are visible.
                    b.recover_until = None;
                    if b.base + b.bytes.len() as u64 != pos {
                        b.base = pos;
                        b.bytes.clear();
                    }
                    b.bytes.extend_from_slice(&chunk[..n]);
                    let end_pos = pos + n as u64;
                    if end_pos > b.received_end {
                        b.received_end = end_pos;
                    }
                    if b.total < end_pos {
                        // Only extend total for unknown-length responses; a known
                        // server total must not be overwritten by bytes observed.
                        if !b.total_known {
                            b.total = end_pos;
                        }
                    }
                    pos += n as u64;
                    // A huge file (an hour-long mix) must not grow without
                    // bound; drop only what the decoder has already played.
                    let len = b.bytes.len() as u64;
                    if len > MAX_BUFFER {
                        let read_pos = state.read_pos.load(Ordering::Relaxed);
                        let keep_from = read_pos.saturating_sub(KEEP_BEHIND);
                        let drop_to = keep_from.min(b.base + len);
                        if drop_to > b.base {
                            let skip = (drop_to - b.base) as usize;
                            b.bytes.drain(..skip);
                            b.base = drop_to;
                        } else {
                            // Reader hasn't consumed enough to evict; wait for progress.
                            while b.bytes.len() as u64 > MAX_BUFFER {
                                if state.stop.load(Ordering::SeqCst)
                                    || state.seek_to.load(Ordering::SeqCst) != u64::MAX
                                {
                                    break;
                                }
                                b = state
                                    .cv
                                    .wait_timeout(b, Duration::from_millis(100))
                                    .unwrap()
                                    .0;
                                let read_pos = state.read_pos.load(Ordering::Relaxed);
                                let keep_from = read_pos.saturating_sub(KEEP_BEHIND);
                                let drop_to = keep_from.min(b.base + b.bytes.len() as u64);
                                if drop_to > b.base {
                                    let skip = (drop_to - b.base) as usize;
                                    b.bytes.drain(..skip);
                                    b.base = drop_to;
                                    break;
                                }
                            }
                        }
                    }
                    state.cv.notify_all();
                }
                Err(e) => {
                    // A CDN can close a length-delimited response mid-body.
                    // ureq reports the incomplete framing as a read error even
                    // though the bytes already buffered give an exact resume
                    // offset. Retry from there with a bounded budget so a
                    // server that repeatedly drops at the same point still
                    // surfaces a real error.
                    if read_any {
                        stalled_retries = 0;
                    } else if pos == 0
                        || stalled_retries >= MAX_STALLED_RETRIES
                        || !state.recovery_alive()
                    {
                        if terminal_error(
                            &state,
                            &mut pos,
                            &mut stalled_retries,
                            format!("audio stream read failed: {e}"),
                        ) {
                            return;
                        }
                        break;
                    } else {
                        stalled_retries += 1;
                    }
                    debug(format_args!(
                        "{}: body read failed ({e}), resuming from {pos}",
                        state.id
                    ));
                    // Brief backoff, but stay responsive to a seek or drop.
                    let paused = std::time::Instant::now();
                    while paused.elapsed() < Duration::from_millis(100 * u64::from(stalled_retries))
                    {
                        if state.stop.load(Ordering::SeqCst)
                            || state.seek_to.load(Ordering::SeqCst) != u64::MAX
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    break;
                }
            }
        }
    }
}

impl std::io::Read for HttpStream {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::sync::atomic::Ordering;
        if out.is_empty() {
            return Ok(0);
        }
        self.state.read_pos.store(self.pos, Ordering::Relaxed);
        let mut b = self.state.buf.lock().unwrap();
        loop {
            if let Some(e) = &b.error {
                return Err(std::io::Error::other(e.clone()));
            }
            if let Some(n) = self.state.sparse_read(self.pos, out) {
                self.pos += n as u64;
                self.state.read_pos.store(self.pos, Ordering::Relaxed);
                return Ok(n);
            }
            let end = b.base + b.bytes.len() as u64;
            if self.pos >= b.base && self.pos < end {
                let off = (self.pos - b.base) as usize;
                let n = (b.bytes.len() - off).min(out.len());
                out[..n].copy_from_slice(&b.bytes[off..off + n]);
                self.pos += n as u64;
                self.state.read_pos.store(self.pos, Ordering::Relaxed);
                return Ok(n);
            }
            let total = b.total.max(self.total);
            if (b.total_known || b.complete) && total > 0 && self.pos >= total {
                return Ok(0);
            }
            if b.complete && self.pos >= end {
                return Ok(0);
            }
            if self.pos < b.base {
                // A jump behind the buffered window; ask the worker for it.
                let target = self.pos;
                drop(b);
                self.state.request_seek(target);
                b = self.state.buf.lock().unwrap();
                let started = std::time::Instant::now();
                loop {
                    if let Some(e) = &b.error {
                        return Err(std::io::Error::other(e.clone()));
                    }
                    let end = b.base + b.bytes.len() as u64;
                    if self.state.sparse_covers(target) || (target >= b.base && target < end) {
                        break;
                    }
                    if b.complete && b.base <= target && target >= end {
                        break;
                    }
                    let (next, _) = self
                        .state
                        .cv
                        .wait_timeout(b, Duration::from_millis(250))
                        .unwrap();
                    b = next;
                    if started.elapsed() > Duration::from_secs(8) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "audio seek stalled",
                        ));
                    }
                }
                continue;
            }
            if self.pos > end && !b.complete {
                // Ahead of the buffer (the worker is still downloading
                // towards it); wait until it catches up.
                let (next, _) = self
                    .state
                    .cv
                    .wait_timeout(b, Duration::from_millis(250))
                    .unwrap();
                b = next;
                if self.state.stop.load(Ordering::SeqCst) {
                    return Ok(0);
                }
                // The wake may mean data, EOF, or a worker error arrived. Let
                // the loop top handle those instead of publishing a stall over
                // bytes that are already available.
                let end_now = b.base + b.bytes.len() as u64;
                if b.error.is_some()
                    || b.complete
                    || self.state.sparse_covers(self.pos)
                    || (self.pos >= b.base && self.pos < end_now)
                {
                    continue;
                }
                // Share the recovery budget with the reconnect worker instead
                // of using this `read` call's own elapsed time: a fresh retry
                // must be allowed to supply bytes before we give up.
                let deadline = *b
                    .recover_until
                    .get_or_insert_with(|| std::time::Instant::now() + RECOVERY_BUDGET);
                if std::time::Instant::now() >= deadline {
                    // Set the error under the same guard that verified the
                    // stall. Dropping `b` before `fail` would let the worker
                    // publish the awaited bytes in between, leaving a sticky
                    // error that hides an available result.
                    b.error = Some("audio stream stalled".to_owned());
                    self.state.cv.notify_all();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "audio stream stalled",
                    ));
                }
                continue;
            }
            let (next, _) = self
                .state
                .cv
                .wait_timeout(b, Duration::from_millis(250))
                .unwrap();
            b = next;
            if self.state.stop.load(Ordering::SeqCst) {
                return Ok(0);
            }
            let end_now = b.base + b.bytes.len() as u64;
            if b.error.is_some()
                || b.complete
                || self.state.sparse_covers(self.pos)
                || (self.pos >= b.base && self.pos < end_now)
            {
                continue;
            }
            let deadline = *b
                .recover_until
                .get_or_insert_with(|| std::time::Instant::now() + RECOVERY_BUDGET);
            if std::time::Instant::now() >= deadline {
                // See the other wait above: record under this guard so a wake
                // that arrived in the meantime cannot be masked by a late
                // sticky error.
                b.error = Some("audio stream stalled".to_owned());
                self.state.cv.notify_all();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "audio stream stalled",
                ));
            }
        }
    }
}

impl HttpStream {
    /// Total size of the remote file in bytes, or 0 when the server did not
    /// give an authoritative total. A buffered prefix is not a total.
    pub fn byte_len(&self) -> u64 {
        self.state
            .buf
            .lock()
            .map(|b| if b.total_known { b.total } else { 0 })
            .unwrap_or(0)
    }
}

impl std::io::Seek for HttpStream {
    fn seek(&mut self, from: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        let b = self.state.buf.lock().unwrap();
        let total = self.total.max(b.total);
        let authoritative = b.total_known;
        let target = match from {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            // Without an authoritative length this is only an estimate from
            // the bytes seen so far; mp4 decoding uses absolute seeks.
            SeekFrom::End(d) => total as i128 + d as i128,
        };
        // An unknown total is only the buffered prefix, not the file size.
        // Clamping to it would silently turn a seek into a fragment past the
        // prefix into a seek to the end of what we already downloaded. Only
        // a server-stated total is a real upper bound. `u64::MAX` is the
        // worker's "no seek queued" sentinel and is never a valid target.
        let upper = if authoritative {
            total as i128
        } else {
            (u64::MAX - 1) as i128
        };
        let target = target.clamp(0, upper) as u64;
        if let Some(e) = &b.error {
            return Err(std::io::Error::other(e.clone()));
        }
        let end = b.base + b.bytes.len() as u64;
        // `clear_at` empties the window and sets its base to the requested
        // offset. Without a strict upper bound, that empty window would report
        // a successful seek before any of the new bytes have arrived.
        if target >= b.base && target < end {
            self.pos = target;
            self.state
                .read_pos
                .store(target, std::sync::atomic::Ordering::Relaxed);
            return Ok(target);
        }
        if authoritative && target >= total {
            self.pos = target;
            self.state
                .read_pos
                .store(target, std::sync::atomic::Ordering::Relaxed);
            return Ok(target);
        }
        // A fragment header is already in memory: the decoder's fragment walk
        // lands here, so this is the common case for an mp4 seek.
        if self.state.sparse_covers(target) {
            self.pos = target;
            self.state
                .read_pos
                .store(target, std::sync::atomic::Ordering::Relaxed);
            return Ok(target);
        }
        // Jumping to a fragment boundary is expected to be served by the
        // background index; let it arrive instead of downloading the same
        // bytes on a second connection.
        let indexed = self.state.is_fragment_start(target);
        drop(b);
        debug(format_args!(
            "{}: seek to {target} (from {from:?}, indexed={indexed})",
            self.state.id
        ));
        if !indexed {
            self.state.request_seek(target);
        }
        let started = std::time::Instant::now();
        let mut retried = false;
        let mut b = self.state.buf.lock().unwrap();
        loop {
            if let Some(e) = &b.error {
                return Err(std::io::Error::other(e.clone()));
            }
            let end = b.base + b.bytes.len() as u64;
            if self.state.sparse_covers(target) || (target >= b.base && target < end) {
                break;
            }
            // Only a known file length lets an unfinished window serve as an
            // EOF boundary. For an unknown-length stream a stale `complete`
            // from before this seek must not report success over bytes that
            // were never fetched; wait for the worker to restart at `target`.
            // Recheck current state: the length may become known while waiting.
            if b.total_known && b.complete && b.base <= target && target >= end {
                break;
            }
            if indexed && !retried && started.elapsed() > Duration::from_secs(3) {
                // The index fetch for this fragment did not arrive (a dropped
                // connection); fall back to an ordinary range request.
                retried = true;
                self.state.request_seek(target);
            }
            let (next, _) = self
                .state
                .cv
                .wait_timeout(b, Duration::from_millis(250))
                .unwrap();
            b = next;
            if started.elapsed() > Duration::from_secs(8) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "audio seek stalled",
                ));
            }
        }
        debug(format_args!(
            "{}: seek to {target} ready in {:?}",
            self.state.id,
            started.elapsed()
        ));
        self.pos = target;
        self.state
            .read_pos
            .store(target, std::sync::atomic::Ordering::Relaxed);
        Ok(target)
    }
}

impl Drop for HttpStream {
    fn drop(&mut self) {
        self.state
            .stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.state.cv.notify_all();
    }
}

/// Resolve a song and return a streaming source plus its duration. Blocks only
/// until the first buffered chunk, which is enough for the mp4 header and the
/// first packets; the rest fills in while the song plays.
pub fn open_stream<F>(id: &str, duration_hint: f64, mut progress: F) -> Result<(HttpStream, f64)>
where
    F: FnMut(&str),
{
    progress("resolving");
    let (url, duration) = resolve_cached(id, &mut |stage| progress(stage))?;
    let duration = if duration > 0.0 {
        duration
    } else {
        duration_hint
    };

    progress("streaming");
    let state = std::sync::Arc::new(StreamState {
        id: id.to_owned(),
        buf: std::sync::Mutex::new(StreamBuf {
            base: 0,
            bytes: Vec::new(),
            received_end: 0,
            total: 0,
            total_known: false,
            complete: false,
            error: None,
            recover_until: None,
        }),
        cv: std::sync::Condvar::new(),
        url,
        seek_to: std::sync::atomic::AtomicU64::new(u64::MAX),
        read_pos: std::sync::atomic::AtomicU64::new(0),
        sparse: std::sync::Mutex::new(Vec::new()),
        moof_starts: std::sync::Mutex::new(Vec::new()),
        stop: std::sync::atomic::AtomicBool::new(false),
    });
    {
        let state = state.clone();
        std::thread::spawn(move || prefetch(state));
    }

    let started = std::time::Instant::now();
    debug(format_args!("{id}: stream started"));
    let mut b = state.buf.lock().unwrap();
    loop {
        if let Some(e) = &b.error {
            let err = e.clone();
            drop(b);
            state.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            state.cv.notify_all();
            bail!("{err}");
        }
        if b.total > 0 && (b.bytes.len() >= STREAM_START || b.complete) {
            break;
        }
        if b.complete {
            if b.bytes.is_empty() {
                drop(b);
                state.stop.store(true, std::sync::atomic::Ordering::SeqCst);
                state.cv.notify_all();
                bail!("the audio stream returned no data");
            }
            if b.total == 0 {
                b.total = b.base + b.bytes.len() as u64;
            }
            break;
        }
        let (next, _) = state
            .cv
            .wait_timeout(b, Duration::from_millis(250))
            .unwrap();
        b = next;
        if started.elapsed() > Duration::from_secs(30) {
            drop(b);
            state.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            state.cv.notify_all();
            bail!("audio stream timed out while buffering");
        }
    }
    let total = b.total;
    // The prefix holds ftyp + moov + sidx, enough to know where every fragment
    // starts. Fetching those headers now makes the decoder's seek walk instant.
    let fragments = if b.base == 0 {
        parse_sidx(&b.bytes)
    } else {
        None
    };
    drop(b);
    if let Some((starts, sizes)) = fragments {
        state.set_fragment_starts(starts.clone());
        if starts.len() > 1 {
            let state = state.clone();
            std::thread::spawn(move || prefetch_moofs(state, starts, sizes));
        }
    }

    Ok((
        HttpStream {
            state,
            pos: 0,
            total,
        },
        duration,
    ))
}

/// True when a complete audio file is already in the cache, so the player can
/// start instantly and offline without touching the network.
pub fn cached_audio(cache: &Path, id: &str) -> Option<(PathBuf, u64)> {
    let out = cache.join(format!("{id}.m4a"));
    let len = fs::metadata(&out).ok()?.len();
    (len > 64 * 1024).then_some((out, len))
}

// ---------------------------------------------------------------------------
// Lyrics (LRCLIB)
// ---------------------------------------------------------------------------

pub fn fetch_lyrics(id: &str, track: &str, artist: &str, duration: f64) -> Lyrics {
    if track.trim().is_empty() {
        return Lyrics::default();
    }

    // Lyrics never change for a video id, so cache the resolved result. This
    // includes "no lyrics" so a miss is not looked up again on every play.
    let cache = cache_path("lyrics", &format!("{id}.json"));
    if let Ok(text) = fs::read_to_string(&cache) {
        if let Ok(mut lyrics) = serde_json::from_str::<Lyrics>(&text) {
            // Plain lyrics are cached without timestamps so a different
            // playback duration can estimate them fresh.
            estimate_plain_timing(&mut lyrics, duration);
            return lyrics;
        }
    }

    let mut lyrics = lookup_lyrics(track, artist, duration);
    // Cache the provider result before estimating: the estimate depends on this
    // playback's duration and must not be frozen into the cache.
    if let Ok(text) = serde_json::to_string(&lyrics) {
        write_cache(&cache, text.as_bytes());
    }
    estimate_plain_timing(&mut lyrics, duration);
    lyrics
}

/// If only plain lyrics are available, estimate timing so the panel can follow
/// playback instead of staying static. Genuine LRC timestamps are preserved.
fn estimate_plain_timing(lyrics: &mut Lyrics, duration: f64) {
    if lyrics.synced || lyrics.lines.is_empty() || duration <= 1.0 {
        return;
    }
    let n = lyrics.lines.len() as f64;
    let step = duration / n;
    for (i, line) in lyrics.lines.iter_mut().enumerate() {
        line.at = Some((i as f64 * step).min(duration));
    }
    lyrics.synced = true;
}

fn lookup_lyrics(track: &str, artist: &str, duration: f64) -> Lyrics {
    let track = clean_track(track);
    let artist = clean_artist(artist);
    if track.is_empty() {
        return Lyrics::default();
    }
    let has_artist = !artist.is_empty() && !artist.eq_ignore_ascii_case("youtube");

    // 1. LRCLIB's direct lookup: the most precise when it hits.
    if has_artist {
        let mut url = format!(
            "https://lrclib.net/api/get?track_name={}&artist_name={}",
            urlencoding::encode(&track),
            urlencoding::encode(&artist),
        );
        if duration > 1.0 {
            url.push_str(&format!("&duration={}", duration.round() as i64));
        }
        if let Some(body) = get_text_opt(&url) {
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                if let Some(lyrics) = lyrics_from_item(&v) {
                    return lyrics;
                }
            }
        }
    }

    // 2. Structured search on track + artist.
    if has_artist {
        let url = format!(
            "https://lrclib.net/api/search?track_name={}&artist_name={}",
            urlencoding::encode(&track),
            urlencoding::encode(&artist),
        );
        if let Some(lyrics) = best_from_search(&url, &track, &artist, duration) {
            return lyrics;
        }
    }

    // 3. Free-text search, then a bare track lookup.
    let q = if has_artist {
        format!("{artist} {track}")
    } else {
        track.clone()
    };
    let url = format!(
        "https://lrclib.net/api/search?q={}",
        urlencoding::encode(&q)
    );
    if let Some(lyrics) = best_from_search(&url, &track, &artist, duration) {
        return lyrics;
    }
    let url = format!(
        "https://lrclib.net/api/search?q={}",
        urlencoding::encode(&track)
    );
    best_from_search(&url, &track, &artist, duration).unwrap_or_default()
}

fn best_from_search(url: &str, track: &str, artist: &str, duration: f64) -> Option<Lyrics> {
    let body = get_text_opt(url)?;
    let v: Value = serde_json::from_str(&body).ok()?;
    let items = v.as_array()?;
    let mut best: Option<(f64, &Value)> = None;
    for item in items {
        let has_synced = item
            .get("syncedLyrics")
            .and_then(|s| s.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        let has_plain = item
            .get("plainLyrics")
            .and_then(|s| s.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if !has_synced && !has_plain {
            continue;
        }
        let score = score_item(item, track, artist, duration);
        if best.map(|(b, _)| score < b).unwrap_or(true) {
            best = Some((score, item));
        }
    }
    best.and_then(|(_, item)| lyrics_from_item(item))
}

fn normalize(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Lower is better. Prefer a synced match with the right names and duration.
fn score_item(item: &Value, track: &str, artist: &str, duration: f64) -> f64 {
    let it_track = normalize(item.get("trackName").and_then(|s| s.as_str()).unwrap_or(""));
    let it_artist = normalize(
        item.get("artistName")
            .and_then(|s| s.as_str())
            .unwrap_or(""),
    );
    let want_track = normalize(track);
    let want_artist = normalize(artist);

    let mut score = 0.0;
    score += name_penalty(&want_track, &it_track) * 1.6;
    if !want_artist.is_empty() {
        score += name_penalty(&want_artist, &it_artist);
    }

    let synced = item
        .get("syncedLyrics")
        .and_then(|s| s.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if !synced {
        score += 4.0;
    }

    let dur = item.get("duration").and_then(|d| d.as_f64()).unwrap_or(0.0);
    if duration > 1.0 && dur > 0.0 {
        // A ten-second difference costs one point.
        score += (dur - duration).abs() / 10.0;
    }
    score
}

fn name_penalty(want: &str, got: &str) -> f64 {
    if want.is_empty() || got.is_empty() {
        1.0
    } else if want == got {
        0.0
    } else if got.contains(want) || want.contains(got) {
        0.8
    } else {
        4.0
    }
}

fn lyrics_from_item(item: &Value) -> Option<Lyrics> {
    if let Some(lrc) = item
        .get("syncedLyrics")
        .and_then(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        let lines = parse_lrc(lrc);
        if !lines.is_empty() {
            return Some(Lyrics {
                lines,
                synced: true,
                _source: "LRCLIB".to_owned(),
            });
        }
    }
    let plain = item
        .get("plainLyrics")
        .and_then(|s| s.as_str())
        .unwrap_or_default();
    let lines: Vec<LyricLine> = plain
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| LyricLine {
            at: None,
            text: l.to_owned(),
        })
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(Lyrics {
            lines,
            synced: false,
            _source: "LRCLIB".to_owned(),
        })
    }
}

/// Parse an LRC file into timestamped lines.
pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let mut times = Vec::new();
        let mut rest = line;
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else { break };
            let tag = &rest[1..end];
            rest = &rest[end + 1..];
            if let Some(secs) = parse_timestamp(tag) {
                times.push(secs);
            }
        }
        let text = rest.trim();
        if text.is_empty() {
            continue;
        }
        for t in times {
            out.push(LyricLine {
                at: Some(t),
                text: text.to_owned(),
            });
        }
    }
    out.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
    out
}

fn parse_timestamp(tag: &str) -> Option<f64> {
    let mut parts = tag.split(':');
    let m: f64 = parts.next()?.trim().parse().ok()?;
    let s: f64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(m * 60.0 + s)
}

// ---------------------------------------------------------------------------
// Title cleanup
// ---------------------------------------------------------------------------

/// Split a YouTube title into `(artist, track)`. When the title has no
/// “Artist - Track” separator, the artist is returned as `"YouTube"` and the
/// caller falls back to the channel name (cleaned with [`clean_artist`]).
pub fn split_title(raw: &str) -> (String, String) {
    let s = clean_track(raw);

    for sep in [" - ", " – ", " — ", " // "] {
        if let Some((a, b)) = s.split_once(sep) {
            let artist = clean_artist(a);
            let track = clean_track(b);
            if !artist.is_empty() && !track.is_empty() {
                return (artist, track);
            }
        }
    }
    (
        "YouTube".to_owned(),
        if s.is_empty() {
            raw.trim().to_owned()
        } else {
            s
        },
    )
}

/// Clean a channel/artist name: drop YouTube's “ - Topic”, “VEVO” and similar
/// suffixes so the player (and LRCLIB) see the real artist.
pub fn clean_artist(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    for suffix in [" - topic", " – topic", " — topic", " topic"] {
        if let Some(v) = strip_suffix_ci(&s, suffix) {
            s = v;
        }
    }
    if let Some(v) = strip_suffix_ci(&s, "vevo") {
        s = v;
    }
    if let Some(v) = strip_suffix_ci(&s, "official") {
        s = v;
    }
    s.trim()
        .trim_end_matches([' ', '-', '–', '—', '|'])
        .trim()
        .to_owned()
}

/// Clean a song title: remove bracketed noise, trailing “Official …” tags and
/// stray separators. Used both for display and for LRCLIB lookups.
pub fn clean_track(raw: &str) -> String {
    let mut cleaned = String::new();
    let mut depth = 0i32;
    for ch in raw.chars() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = (depth - 1).max(0),
            _ if depth == 0 => cleaned.push(ch),
            _ => {}
        }
    }
    let mut s = cleaned
        .replace('|', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    s = s.trim_matches([' ', '-', ':']).trim().to_owned();

    // Remove trailing descriptors, possibly stacked (“Official Video HD”).
    const NOISE: &[&str] = &[
        "official music video",
        "official lyric video",
        "official video",
        "official audio",
        "music video",
        "lyric video",
        "lyrics video",
        "visualizer",
        "lyrics",
        "remastered",
        "remaster",
        "explicit",
        "hd",
        "hq",
        "4k",
        "audio",
        "video",
    ];
    loop {
        let lower = s.to_lowercase();
        let mut changed = false;
        for noise in NOISE {
            if !lower.ends_with(noise) {
                continue;
            }
            let cut = s.len() - noise.len();
            let before = &s[..cut];
            let boundary = before
                .chars()
                .last()
                .map(|c| c.is_whitespace() || matches!(c, '-' | '–' | '—' | '|' | ':'))
                .unwrap_or(true);
            if !boundary {
                continue;
            }
            s = before
                .trim_end_matches([' ', '-', '–', '—', '|', ':'])
                .trim()
                .to_owned();
            changed = true;
            break;
        }
        if !changed {
            break;
        }
    }
    s
}

fn strip_suffix_ci(s: &str, suffix: &str) -> Option<String> {
    let lower = s.to_lowercase();
    if lower.ends_with(suffix) {
        Some(s[..s.len() - suffix.len()].trim_end().to_owned())
    } else {
        None
    }
}

pub fn require_key(key: Option<&str>) -> Result<String> {
    match key {
        Some(k) if !k.trim().is_empty() => Ok(k.trim().to_owned()),
        _ => Err(anyhow!(
            "No YouTube API key yet — add one in Settings to search YouTube."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_is_validated_before_use() {
        let valid = parse_stream_range("bytes 0-131071/262144").expect("valid range");
        assert_eq!(valid.start, 0);
        assert_eq!(valid.end, 131_071);
        assert_eq!(valid.total, Some(262_144));

        let unknown_total = parse_stream_range("bytes 131072-262143/*").expect("star total");
        assert_eq!(unknown_total.total, None);

        // Malformed headers must not become an EOF boundary.
        assert!(parse_stream_range("bytes 0-131071/100000").is_none());
        assert!(parse_stream_range("bytes 9-3/100").is_none());
        assert!(parse_stream_range("bytes 0-9/0").is_none());
        assert!(parse_stream_range("items 0-9/10").is_none());
    }

    #[test]
    fn range_units_and_unsatisfied_totals_are_case_insensitive() {
        let upper = parse_stream_range("Bytes 0-1023/4096").expect("upper-case unit");
        assert_eq!(upper.total, Some(4096));
        assert!(parse_content_range("BYTES 0-9/10").is_some());

        assert_eq!(
            parse_unsatisfied_range_total("bytes */8192"),
            Some(Some(8192))
        );
        assert_eq!(parse_unsatisfied_range_total("BYTES */ *"), Some(None));
        assert_eq!(parse_unsatisfied_range_total("bytes 0-9/10"), None);
    }

    #[test]
    fn lrc_lines_are_timestamped_and_sorted() {
        let lrc = "[00:12.50]second\n[00:03.00][00:20.00]first\n[ar:Artist]\n\n";
        let lines = parse_lrc(lrc);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "first");
        assert!((lines[0].at.unwrap() - 3.0).abs() < 1e-9);
        assert_eq!(lines[1].text, "second");
        assert!((lines[1].at.unwrap() - 12.5).abs() < 1e-9);
        assert_eq!(lines[2].text, "first");
        assert!((lines[2].at.unwrap() - 20.0).abs() < 1e-9);
    }

    #[test]
    fn lrc_ignores_metadata_tags() {
        let lines = parse_lrc("[ti:Song]\n[00:01.00]hello\n");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "hello");
    }

    #[test]
    fn title_noise_is_stripped() {
        let (artist, track) = split_title("Aoi Tanaka - Clear Water (Official Music Video)");
        assert_eq!(artist, "Aoi Tanaka");
        assert_eq!(track, "Clear Water");
    }

    #[test]
    fn title_without_separator_falls_back_to_channel() {
        let (artist, track) = split_title("Clear Water [Official Audio]");
        assert_eq!(artist, "YouTube");
        assert_eq!(track, "Clear Water");
    }

    #[test]
    fn topic_and_vevo_channels_are_cleaned() {
        assert_eq!(clean_artist("Aoi Tanaka - Topic"), "Aoi Tanaka");
        assert_eq!(clean_artist("AdeleVEVO"), "Adele");
        assert_eq!(clean_artist("Adele VEVO"), "Adele");
    }

    #[test]
    fn trailing_video_noise_is_stripped() {
        let (artist, track) = split_title("Radiohead - Creep Official Video HD");
        assert_eq!(artist, "Radiohead");
        assert_eq!(track, "Creep");
        assert_eq!(clean_track("Creep (Official Music Video)"), "Creep");
    }

    #[test]
    fn pipes_are_not_artist_separators() {
        let (artist, track) = split_title("Kannukulla Video Song | Dude | Pradeep");
        assert_eq!(artist, "YouTube");
        assert_eq!(track, "Kannukulla Video Song Dude Pradeep");
    }

    #[test]
    fn songs_with_audio_in_the_name_are_not_cut() {
        assert_eq!(clean_track("Claudio"), "Claudio");
        assert_eq!(clean_track("Audio"), "");
    }

    #[test]
    fn empty_key_is_rejected() {
        assert!(require_key(None).is_err());
        assert!(require_key(Some("   ")).is_err());
        assert_eq!(require_key(Some(" key ")).unwrap(), "key");
    }

    #[test]
    #[ignore = "network"]
    fn bad_api_key_reports_googles_message() {
        let err = search("INVALID_TEST_KEY", "test")
            .expect_err("an invalid key must fail")
            .to_string();
        assert!(
            err.to_lowercase().contains("api key not valid"),
            "unexpected error: {err}"
        );
    }

    #[test]
    #[ignore = "network"]
    fn ipv4_probe_completes() {
        let _ = prefers_ipv4();
    }

    #[test]
    #[ignore = "network"]
    fn lyrics_found_for_a_known_song() {
        let id = "suisho-network-test-creep";
        let _ = std::fs::remove_file(
            crate::config::cache_dir()
                .join("lyrics")
                .join(format!("{id}.json")),
        );
        // `fetch_lyrics` estimates timing for plain-only results, so assert
        // provider sync on the raw lookup before that estimation runs.
        let provider = lookup_lyrics("Creep", "Radiohead", 238.0);
        assert!(!provider.lines.is_empty(), "LRCLIB returned no lyrics");
        assert!(provider.synced, "expected time-synced lyrics from LRCLIB");
        let lyrics = fetch_lyrics(id, "Creep", "Radiohead", 238.0);
        assert!(!lyrics.lines.is_empty(), "LRCLIB returned no lyrics");
        assert!(
            lyrics.synced,
            "expected followable timing from fetch_lyrics"
        );
        eprintln!("{} lyric lines", lyrics.lines.len());
    }

    #[test]
    #[ignore = "network"]
    fn search_returns_videos_and_thumbnails() {
        let cfg = crate::config::Config::load();
        let key = cfg.key().expect("a YouTube API key in the config");
        let started = std::time::Instant::now();
        let videos = search(key, "clear water").expect("search");
        assert!(!videos.is_empty(), "no results");
        assert!(!videos[0].title.is_empty(), "untitled result");
        let thumb = fetch_thumb(&videos[0].id).expect("thumbnail");
        assert!(!thumb.is_empty(), "empty thumbnail");
        let image = image::load_from_memory(&thumb).expect("decode thumbnail");
        assert!(image.width() >= 100, "unexpected thumbnail size");
        eprintln!(
            "search + thumbnail in {:?} ({} results)",
            started.elapsed(),
            videos.len()
        );
    }

    #[test]
    #[ignore = "network"]
    fn downloads_and_decodes_audio() {
        let cache = std::env::temp_dir().join("suisho-download-test");
        let _ = std::fs::remove_dir_all(&cache);
        let (path, duration) =
            download_audio(&cache, "jNQXAC9IVRw", 0.0, |_, _, _| {}).expect("yt-dlp download");
        assert!(path.exists(), "missing {}", path.display());
        assert!(duration > 1.0, "duration was {duration}");

        let file = std::fs::File::open(&path).unwrap();
        let mut decoder = rodio::Decoder::try_from(file).expect("decode AAC/M4A");
        assert!(decoder.next().is_some(), "decoder produced no samples");
    }

    #[test]
    #[ignore = "network"]
    fn streams_and_seeks_without_writing_a_file() {
        use rodio::Source;

        let started = std::time::Instant::now();
        let (http, duration) = open_stream("jNQXAC9IVRw", 0.0, |_| {}).expect("open stream");
        let opened = started.elapsed();
        let total = http.byte_len();
        assert!(
            total > 64 * 1024,
            "byte_len was {total}, duration {duration}"
        );

        let build_started = std::time::Instant::now();
        let mut decoder = rodio::Decoder::builder()
            .with_data(http)
            .with_byte_len(total)
            .with_hint("m4a")
            .with_coarse_seek(true)
            .build()
            .expect("decode stream");
        let built = build_started.elapsed();
        let decoded = Source::total_duration(&decoder);
        let sample_started = std::time::Instant::now();
        assert!(decoder.next().is_some(), "decoder produced no samples");
        let first_sample = sample_started.elapsed();
        eprintln!(
            "stream opened in {opened:?}, probed in {built:?}, first sample in {first_sample:?} \
             (bytes {total}, duration {duration}, container {decoded:?})"
        );

        let seek_started = std::time::Instant::now();
        decoder
            .try_seek(Duration::from_secs(5))
            .expect("seek a stream");
        assert!(decoder.next().is_some(), "no samples after seeking");
        eprintln!("stream seek in {:?}", seek_started.elapsed());
    }

    #[test]
    #[ignore = "network"]
    fn seeks_a_long_fragmented_stream() {
        use rodio::Source;

        let id = std::env::var("SUISHO_TEST_ID").unwrap_or_else(|_| "VOhdKG24Et8".to_owned());
        let started = std::time::Instant::now();
        let (http, duration) = open_stream(&id, 0.0, |_| {}).expect("open stream");
        let opened = started.elapsed();
        let total = http.byte_len();
        eprintln!("{id}: opened in {opened:?} (bytes {total}, duration {duration:.1})");

        let build_started = std::time::Instant::now();
        let mut decoder = rodio::Decoder::builder()
            .with_data(http)
            .with_byte_len(total)
            .with_hint("m4a")
            .with_coarse_seek(true)
            .build()
            .expect("decode stream");
        let built = build_started.elapsed();
        let decoded = Source::total_duration(&decoder);
        let sample_started = std::time::Instant::now();
        assert!(decoder.next().is_some(), "decoder produced no samples");
        eprintln!(
            "{id}: probed in {built:?}, first sample in {:?} (container {decoded:?})",
            sample_started.elapsed()
        );

        for secs in [30u64, 90, 150, 60, 240] {
            if secs as f64 >= duration {
                continue;
            }
            let seek_started = std::time::Instant::now();
            decoder
                .try_seek(Duration::from_secs(secs))
                .expect("seek a stream");
            let seek = seek_started.elapsed();
            let sample_started = std::time::Instant::now();
            assert!(decoder.next().is_some(), "no samples after seeking");
            eprintln!(
                "{id}: seek to {secs}s in {seek:?}, next sample in {:?}",
                sample_started.elapsed()
            );
        }
    }
}
