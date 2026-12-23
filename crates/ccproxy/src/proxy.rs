//! Outbound proxy selection for every upstream connection.
//!
//! `ureq` only reads the proxy environment variables when built with its
//! `proxy-from-env` feature, and even then its resolution order is wrong here:
//! it prefers `ALL_PROXY` over `HTTPS_PROXY` and has no `NO_PROXY` support at
//! all. The Rust build therefore went direct while the Node build tunnelled
//! through the system proxy — the whole reason a working install "broke" on
//! upgrade. Selection happens here explicitly instead, so what the proxy does
//! is readable from the config file and provable from the startup log.
//!
//! Three policies, from [`crate::config::ProxySetting`]:
//!
//! - `default` — probe the system proxy; keep it only if the probe succeeds,
//!   otherwise fall back to direct. A *preference*: a dead system proxy costs
//!   one probe at startup and then gets out of the way.
//! - `direct` — never proxy.
//! - an explicit URL — always proxy. An *instruction*: a wrong proxy must
//!   surface as errors, not be silently bypassed into looking like a flaky
//!   upstream.
//!
//! **The probe only covers startup.** A proxy that is alive at boot and dies
//! later (a Clash exit node failing, a tunnel daemon restarting) used to keep
//! every request pointed at it until someone noticed and restarted the proxy.
//! Under the `default` policy that gap is closed at runtime: a proxied
//! attempt that fails with [`TransportFault::is_proxy_attributable`]
//! increments a streak, any proxied attempt that reaches the upstream clears
//! it, and three consecutive faults abandon the proxy and go direct (a
//! warning names the streak). Attempts routed direct — loopback, `noProxy`
//! hosts, a `direct` plan — are ignored in both directions: they never prove
//! anything about the proxy.
//!
//! Abandonment is not permanent. When the `autoRecoverProxy` setting is on
//! (the default) a background thread probes once a minute while the plan is
//! degraded and re-enables the proxy as soon as a request through it succeeds
//! again — the same path recovers a system proxy that was simply not up yet at
//! startup. With the switch off a fallback lasts until the next restart. The
//! explicit-URL policy never degrades at all: there the operator asked for
//! that hop specifically, so a dead proxy keeps failing loudly.
//!
//! `NO_PROXY` is served by holding two agents — proxied and direct — and
//! choosing per URL host, which is the only way to honour the list on `ureq`
//! 2.x (it has no per-request bypass hook). Loopback is always exempt.

use crate::config::{Config, ProxySetting};
use crate::upstream::TransportFault;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

/// Consecutive proxy-attributable transport failures that condemn the proxy.
///
/// One request already retries twice internally ([`crate::upstream`] sends up
/// to three attempts), so this is "one whole generation never got a handshake
/// through the proxy". A single reset is ordinary noise — Clash nodes reset
/// connections all the time without being dead — while three in a row with no
/// attempt reaching the upstream is the signature of a tunnel that accepts the
/// `CONNECT` and then closes it (the failure that produced `tls connection init
/// failed: unexpected end of file` in production).
const PROXY_FAULT_LIMIT: u32 = 3;

/// How long a proxy probe may take before it is judged unusable.
///
/// Short on purpose: the startup probe gates the listener, and a proxy too
/// slow to complete a small request would make every real request worse than
/// going direct.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a degraded proxy is probed for recovery.
const RECOVERY_INTERVAL: Duration = Duration::from_secs(60);

/// What a probe fetches. A real host on the far side of the proxy that answers
/// cheaply and needs no API key.
const PROBE_URL: &str = "https://api.commandcode.ai/health";

/// The resolved egress plan: how to reach the network, plus the log note.
pub struct Egress {
    /// The proxy to use whenever the plan is not degraded. `None` means direct
    /// for every host, which is also what a non-recoverable fallback leaves.
    proxy: Option<ureq::Proxy>,
    /// The proxy URL, kept so the recovery probe can re-dial it after a
    /// fallback. `Some` exactly when `proxy` is `Some`.
    proxy_url: Option<String>,
    /// Whether the proxy may be abandoned at runtime — that is, whether the
    /// policy was a preference (`default`) rather than an instruction (an
    /// explicit URL). `false` pins the plan for the process's lifetime.
    auto_fallback: bool,
    /// Whether a degraded proxy is re-enabled when a recovery probe succeeds
    /// (the `autoRecoverProxy` setting). Only ever set on a recoverable plan.
    auto_recover: bool,
    /// The proxy was abandoned mid-flight; read on every request so the next
    /// attempt after the verdict already dials direct.
    degraded: AtomicBool,
    /// Consecutive proxy-attributable failures. Any attempt that reached the
    /// upstream resets it, so only an unbroken run can condemn the proxy.
    consecutive_faults: AtomicU32,
    no_proxy: Vec<String>,
    /// One-line description of the decision, printed at startup.
    pub note: String,
}

/// The egress route one request takes, as a type rather than a bool.
///
/// The transport classifier consumes this, and a bare `bool` there was flagged
/// in review as violating the repo's own rule that arguments carry meaning
/// through types. It also reads better at the call site: `Route::ViaProxy`
/// states what happened; `true` does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Straight to the target host.
    Direct,
    /// Through the configured egress proxy.
    ViaProxy,
}

impl Egress {
    /// Whether `url`'s host is exempt from the proxy.
    ///
    /// A degraded plan exempts everything: once the proxy is abandoned the
    /// route is direct for every host, and saying otherwise would put
    /// [`Route::ViaProxy`] on faults the proxy no longer carries.
    fn bypasses(&self, url: &str) -> bool {
        if self.proxy.is_none() || self.is_degraded() {
            return true;
        }
        let Some(host) = host_of(url) else {
            return false;
        };
        let host = host.to_ascii_lowercase();
        if host == "localhost" || host == "127.0.0.1" || host == "::1" {
            return true;
        }
        self.no_proxy.iter().any(|e| {
            let e = e.trim_start_matches('.').to_ascii_lowercase();
            host == e || host.ends_with(&format!(".{e}"))
        })
    }

    /// Whether the proxy has been abandoned for this process.
    #[must_use]
    pub fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }

    /// Whether a proxy was selected and is still in use.
    #[must_use]
    pub fn is_proxied(&self) -> bool {
        self.proxy.is_some() && !self.is_degraded()
    }

    /// The plan's live state as one snapshot: `(proxied, degraded)`.
    ///
    /// Derived from a single read of the degraded flag, so a concurrent flip
    /// cannot yield an impossible pair like `(true, true)` in `/health`.
    #[must_use]
    pub fn state(&self) -> (bool, bool) {
        let degraded = self.is_degraded();
        (self.proxy.is_some() && !degraded, degraded)
    }

    /// Account for one upstream attempt, and abandon a dead proxy once the
    /// evidence is decisive.
    ///
    /// `route` is how the attempt actually travelled. A [`Route::Direct`]
    /// attempt — loopback, a `noProxy` host, or any plan with no proxy — says
    /// nothing about the proxy in either direction: it is ignored rather than
    /// allowed to condemn it or clear a streak built by proxied traffic.
    ///
    /// `fault` is `None` when a proxied attempt produced a response: reaching
    /// the upstream — even with an HTTP error status — proves the proxy carried
    /// the traffic, so it clears the streak. A fault that is *not*
    /// proxy-attributable (a header timeout, say) proves the same thing and is
    /// treated identically; only [`TransportFault::is_proxy_attributable`]
    /// classes keep a streak alive, because only they are consistent with a
    /// tunnel that never reached the far side.
    ///
    /// No-op unless the attempt went through the proxy, the policy is a
    /// preference, and the proxy is still in use, so an explicit URL keeps
    /// failing loudly as its own documentation promises.
    pub fn report_attempt(&self, route: Route, fault: Option<&TransportFault>) {
        if route == Route::Direct
            || !self.auto_fallback
            || self.proxy.is_none()
            || self.is_degraded()
        {
            return;
        }
        let attributable = fault.is_some_and(TransportFault::is_proxy_attributable);
        if !attributable {
            // Proof of life, or at least of a working tunnel: forget the run.
            self.consecutive_faults.store(0, Ordering::Relaxed);
            return;
        }
        let streak = self
            .consecutive_faults
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if streak < PROXY_FAULT_LIMIT {
            return;
        }
        // `swap` rather than `store`: only the thread that flips the flag logs,
        // so a burst of failures cannot print the verdict several times.
        if !self.degraded.swap(true, Ordering::Relaxed) {
            let tail = if self.auto_recover {
                format!(
                    "已放弃代理，改走直连；每 {} 秒探测一次，代理恢复后自动切回",
                    RECOVERY_INTERVAL.as_secs()
                )
            } else {
                "已放弃代理，改走直连，直到下次重启".to_string()
            };
            crate::log::warn(&format!(
                "出站代理连续 {streak} 次传输失败（连接在 TLS 握手前就被中断）——{tail}。\
                 proxy=\"default\" 允许回退；要强制走该代理请把 ccproxy.json 的 proxy 设成它的地址"
            ));
        }
    }

    /// Re-enable a degraded proxy after a successful recovery probe.
    ///
    /// Returns `true` only for the call that actually flips the state, so the
    /// caller logs the recovery exactly once. Nothing happens when the switch
    /// is off, the plan was never recoverable (`direct`, an explicit URL), or
    /// the plan is not currently degraded — a misconfigured flag on a pinned
    /// plan cannot make it silently start proxying.
    #[must_use]
    pub fn recover_if_healthy(&self, healthy: bool) -> bool {
        if !healthy || !self.auto_recover || !self.auto_fallback || self.proxy.is_none() {
            return false;
        }
        if !self.degraded.swap(false, Ordering::Relaxed) {
            return false;
        }
        // A fresh start: the old streak belonged to the outage, not to the
        // first failure after the proxy came back.
        self.consecutive_faults.store(0, Ordering::Relaxed);
        true
    }

    /// The proxy to apply to `url`: `Some` only when one is configured and the
    /// host is not exempt.
    fn proxy_for(&self, url: &str) -> Option<ureq::Proxy> {
        if self.bypasses(url) {
            None
        } else {
            self.proxy.clone()
        }
    }

    /// The route a request to `url` takes under this plan.
    ///
    /// Per-URL on purpose: loopback and `noProxy` hosts bypass the proxy, so
    /// their failures are the upstream's even when a proxy is configured.
    #[must_use]
    pub fn route_for(&self, url: &str) -> Route {
        if self.proxy_for(url).is_some() {
            Route::ViaProxy
        } else {
            Route::Direct
        }
    }
}

/// Build an agent for `url` with the egress decision baked in and the given
/// per-request timeouts.
///
/// The timeouts must be fixed at build time: `ureq` 2.x has no per-request
/// connect/read override, and its whole-request `.timeout()` would cap a
/// generation, which is forbidden. So the agent carries them, and callers with
/// a different deadline get their own agent — but always with the *same* proxy
/// decision, which is the invariant that matters.
#[must_use]
pub fn agent_with_timeouts(url: &str, connect_ms: u64, write_ms: u64, read_ms: u64) -> ureq::Agent {
    let proxy = installed().proxy_for(url);
    let builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(connect_ms))
        .timeout_write(Duration::from_millis(write_ms))
        .timeout_read(Duration::from_millis(read_ms));
    match proxy {
        Some(p) => builder.proxy(p).build(),
        None => builder.build(),
    }
}

/// The host out of `https://host:port/path`, lowercased, without the port.
fn host_of(url: &str) -> Option<&str> {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    // A bracketed IPv6 literal keeps its brackets only in the port split.
    if let Some(stripped) = host.strip_prefix('[') {
        return stripped.split(']').next();
    }
    Some(host.split(':').next().unwrap_or(host))
}

static EGRESS: OnceLock<Egress> = OnceLock::new();

/// Resolve and install the egress plan. The first call wins.
pub fn init(config: &Config) -> &'static Egress {
    EGRESS.get_or_init(|| resolve(config))
}

/// The installed plan; falls back to direct when nothing initialised it, so a
/// test or embedder that skipped [`init`] still gets a working agent.
fn installed() -> &'static Egress {
    EGRESS.get_or_init(|| resolve(&fallback_config()))
}

/// The startup description of the chosen egress.
#[must_use]
pub fn note() -> &'static str {
    installed().note.as_str()
}

/// The route a request to `url` takes under the installed egress plan.
///
/// Used by the transport classifier to tell a dead proxy from a dead upstream:
/// the connect-timeout symptom is identical, but which thing to check first is
/// not. Per-URL because the plan exempts loopback and `noProxy` hosts.
#[must_use]
pub fn route_for(url: &str) -> Route {
    installed().route_for(url)
}

/// Account for one upstream attempt against the installed egress plan.
///
/// The attempt layer calls this once per attempt with the route it took and
/// the classified fault (`None` when a response arrived). Kept here rather
/// than in `upstream` so the verdict — degrade or keep — is made by the module
/// that owns the policy.
pub fn report_attempt(route: Route, fault: Option<&TransportFault>) {
    installed().report_attempt(route, fault);
}

/// The installed plan's live state, for `/health`: `(proxied, degraded)`.
///
/// The startup note describes the decision made at boot; this reports what is
/// true now, which is the difference that matters after a runtime fallback
/// (and after a recovery brings the proxy back).
#[must_use]
pub fn live_state() -> (bool, bool) {
    installed().state()
}

/// Start the background probe that re-enables a degraded proxy.
///
/// Only a recoverable plan starts a thread (`default` policy with the
/// `autoRecoverProxy` switch on); a direct, pinned, or switch-off plan adds no
/// background work. The loop sleeps a minute between checks and only dials
/// the proxy while the plan is degraded — a healthy plan never spends a probe.
pub fn spawn_recovery() {
    let plan = installed();
    if !plan.auto_recover || !plan.auto_fallback || plan.proxy_url.is_none() {
        return;
    }
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("ccproxy-proxy-recover".into())
        .spawn(|| loop {
            std::thread::sleep(RECOVERY_INTERVAL);
            let plan = installed();
            if !plan.is_degraded() {
                continue;
            }
            let Some(url) = plan.proxy_url.as_deref() else {
                continue;
            };
            if plan.recover_if_healthy(probe(url)) {
                crate::log::info(&format!(
                    "出站代理 {url} 探测通过，已自动恢复走代理（此前因故障降级为直连）"
                ));
            }
        });
    if spawned.is_err() {
        crate::log::warn("无法启动代理自动恢复线程");
    }
}

fn fallback_config() -> Config {
    Config {
        host: "127.0.0.1".into(),
        port: 8787,
        cc_api_base: crate::config::DEFAULT_CC_API_BASE.into(),
        cc_version: crate::config::DEFAULT_CC_VERSION.into(),
        log_level: "info".into(),
        cors_origin: "*".into(),
        upstream_timeout_ms: 600_000,
        idle_timeout_ms: 120_000,
        no_output_timeout_ms: 30_000,
        no_output_retries: 3,
        max_body_bytes: 10 * 1024 * 1024,
        image_compress: crate::image_compress::ImageCompressConfig::default(),
        proxy: ProxySetting::Default,
        no_proxy: Vec::new(),
        auto_recover_proxy: crate::config::AUTO_RECOVER_PROXY_DEFAULT,
    }
}

/// Assemble a plan. Whether a proxy is usable is derived from `proxy` itself:
/// every branch either has one or is direct, and letting the two drift apart
/// is how a plan ends up claiming to proxy nothing. `proxy_url` travels with
/// `proxy` — `Some` exactly when the recovery probe has a URL to dial.
fn plan(
    proxy: Option<ureq::Proxy>,
    proxy_url: Option<String>,
    auto_fallback: bool,
    auto_recover: bool,
    degraded: bool,
    no_proxy: Vec<String>,
    note: String,
) -> Egress {
    debug_assert_eq!(proxy.is_some(), proxy_url.is_some());
    Egress {
        proxy,
        proxy_url,
        auto_fallback,
        auto_recover: auto_fallback && auto_recover,
        degraded: AtomicBool::new(degraded),
        consecutive_faults: AtomicU32::new(0),
        no_proxy,
        note,
    }
}

fn resolve(config: &Config) -> Egress {
    let no_proxy = config.no_proxy.clone();
    match &config.proxy {
        // An instruction, not a preference: nothing to fall back to.
        ProxySetting::Direct => plan(
            None,
            None,
            false,
            false,
            false,
            no_proxy,
            "出站代理: 直连（配置为 direct）".into(),
        ),
        ProxySetting::Explicit(url) => match ureq::Proxy::new(url.as_str()) {
            // An explicit URL is pinned: `auto_fallback` stays false so a dying
            // proxy keeps producing errors instead of being silently bypassed
            // into looking like a flaky upstream.
            Ok(p) => plan(
                Some(p),
                Some(url.clone()),
                false,
                false,
                false,
                no_proxy,
                format!("出站代理: {url}（配置为显式，始终使用）"),
            ),
            Err(e) => {
                // The policy says "always proxy", so an unparseable URL is a
                // configuration error the user must see, not a reason to go
                // direct behind their back.
                crate::log::error(&format!(
                    "出站代理地址无法解析（{url}）: {e}；请修正 ccproxy.json 的 proxy 字段"
                ));
                plan(
                    None,
                    None,
                    false,
                    false,
                    false,
                    no_proxy,
                    format!("出站代理: 配置无效（{url}）— 地址无法解析，请修正配置"),
                )
            }
        },
        ProxySetting::Default => match system_proxy() {
            None => plan(
                None,
                None,
                false,
                false,
                false,
                no_proxy,
                "出站代理: 直连（系统未配置代理）".into(),
            ),
            Some(url) => match ureq::Proxy::new(url.as_str()) {
                // The probe proves the proxy worked at startup; the runtime
                // streak catches it dying later.
                Ok(p) if probe(&url) => plan(
                    Some(p),
                    Some(url.clone()),
                    true,
                    config.auto_recover_proxy,
                    false,
                    no_proxy,
                    format!("出站代理: {url}（系统代理，探测通过；失败可自动回退直连）"),
                ),
                // Configured but not answering yet (the proxy starts before
                // Clash does, or the tunnel is mid-restart). With the recovery
                // switch on, keep the proxy degraded instead of discarding it,
                // so the background probe can bring it back without a restart.
                Ok(p) if config.auto_recover_proxy => {
                    crate::log::warn(&format!(
                        "系统代理 {url} 探测失败；先走直连，每 {} 秒重试一次，恢复后自动切回\
                         （要立即强制使用请把 proxy 设为该地址）",
                        RECOVERY_INTERVAL.as_secs()
                    ));
                    plan(
                        Some(p),
                        Some(url.clone()),
                        true,
                        true,
                        true,
                        no_proxy,
                        format!(
                            "出站代理: 直连（系统代理 {url} 探测失败，每 {} 秒重试，恢复后自动切回）",
                            RECOVERY_INTERVAL.as_secs()
                        ),
                    )
                }
                Ok(_) => {
                    crate::log::warn(&format!(
                        "系统代理 {url} 探测失败；回退直连（proxy=\"default\" 允许回退，\
                         要强制使用请把 proxy 设为该地址）"
                    ));
                    plan(
                        None,
                        None,
                        false,
                        false,
                        false,
                        no_proxy,
                        format!("出站代理: 直连（系统代理 {url} 探测失败，已回退）"),
                    )
                }
                Err(e) => {
                    crate::log::warn(&format!("系统代理地址无法解析（{url}）: {e}；回退直连"));
                    plan(
                        None,
                        None,
                        false,
                        false,
                        false,
                        no_proxy,
                        "出站代理: 直连（系统代理地址无法解析）".into(),
                    )
                }
            },
        },
    }
}

/// The system proxy: `HTTPS_PROXY` first (a hand-started proxy follows its
/// shell), then the Windows registry — the same two sources the tray uses.
#[must_use]
pub fn system_proxy() -> Option<String> {
    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(normalize(v));
            }
        }
    }
    registry_proxy()
}

fn normalize(url: &str) -> String {
    if url.contains("://") {
        url.to_string()
    } else {
        format!("http://{url}")
    }
}

#[cfg(windows)]
fn registry_proxy() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").ok()?;
    if enabled == 0 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    pick_https(&server)
}

#[cfg(not(windows))]
fn registry_proxy() -> Option<String> {
    None
}

/// Choose the `https` entry out of `https=a:1;http=b:2`, else `http`, else a
/// bare `host:port`.
///
/// Only the registry reader calls this, so on a platform without one the
/// function is compiled out — otherwise `-D warnings` fails non-Windows builds
/// with `pick_https is never used`. The unit test below covers the parsing
/// everywhere, which is why `test` keeps it alive too.
#[cfg(any(windows, test))]
fn pick_https(server: &str) -> Option<String> {
    let mut http = None;
    for part in server.split(';') {
        let Some((scheme, host)) = part.split_once('=') else {
            continue;
        };
        match scheme.trim() {
            "https" => return Some(format!("https://{}", host.trim())),
            "http" => http = Some(format!("http://{}", host.trim())),
            _ => {}
        }
    }
    let bare = server.trim();
    if !bare.is_empty() && !bare.contains('=') {
        return Some(normalize(bare));
    }
    http
}

/// Whether a request through `url` reaches upstream.
///
/// A real request, not a TCP connect: a proxy that accepts the socket but
/// cannot forward is unusable, and only a completed exchange proves otherwise.
/// Any HTTP response counts as success — the question is whether the proxy
/// carries traffic, not whether the request was valid — so only a transport
/// failure fails the probe.
fn probe(url: &str) -> bool {
    let Ok(proxy) = ureq::Proxy::new(url) else {
        return false;
    };
    let agent = ureq::AgentBuilder::new()
        .proxy(proxy)
        .timeout_connect(PROBE_TIMEOUT)
        .timeout_read(PROBE_TIMEOUT)
        .timeout_write(PROBE_TIMEOUT)
        .build();
    !matches!(agent.get(PROBE_URL).call(), Err(ureq::Error::Transport(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PROXY: &str = "http://127.0.0.1:7897";

    /// A `default`-policy plan: the proxy is present and degradable, and the
    /// recovery switch is off unless the test asks for it.
    fn planned(no_proxy: &[&str], auto_recover: bool, degraded: bool) -> Egress {
        plan(
            Some(ureq::Proxy::new(TEST_PROXY).unwrap()),
            Some(TEST_PROXY.into()),
            true,
            auto_recover,
            degraded,
            no_proxy.iter().map(|s| (*s).to_string()).collect(),
            String::new(),
        )
    }

    fn egress_with(no_proxy: &[&str]) -> Egress {
        planned(no_proxy, false, false)
    }

    /// An explicit-URL plan: the proxy is pinned, so it must never be abandoned.
    fn pinned_egress() -> Egress {
        plan(
            Some(ureq::Proxy::new(TEST_PROXY).unwrap()),
            Some(TEST_PROXY.into()),
            false,
            false,
            false,
            Vec::new(),
            String::new(),
        )
    }

    fn direct_egress() -> Egress {
        plan(None, None, false, false, false, Vec::new(), String::new())
    }

    #[test]
    fn host_is_extracted_from_every_url_shape() {
        assert_eq!(
            host_of("https://api.commandcode.ai/alpha/generate"),
            Some("api.commandcode.ai")
        );
        assert_eq!(host_of("http://127.0.0.1:8787/webui"), Some("127.0.0.1"));
        assert_eq!(
            host_of("https://user:pw@h.example:443/x"),
            Some("h.example")
        );
        assert_eq!(host_of("https://[::1]:8080/x"), Some("::1"));
        assert_eq!(host_of("api.example.com:80"), Some("api.example.com"));
    }

    #[test]
    fn loopback_always_bypasses_the_proxy() {
        // The proxy dials nothing on loopback today, but a config that routed
        // it through Clash would break the WebUI in a way that looks unrelated.
        let e = egress_with(&[]);
        assert!(e.bypasses("http://127.0.0.1:8787/webui"));
        assert!(e.bypasses("http://localhost:1/x"));
        assert!(e.bypasses("http://[::1]:2/x"));
        assert!(!e.bypasses("https://api.commandcode.ai/x"));
    }

    #[test]
    fn the_no_proxy_list_matches_hosts_and_subdomains() {
        let e = egress_with(&["example.com", ".internal"]);
        assert!(e.bypasses("https://example.com/x"));
        assert!(e.bypasses("https://a.example.com/x"));
        assert!(e.bypasses("https://host.internal/x"));
        // A suffix must fall on a label boundary, not mid-name.
        assert!(!e.bypasses("https://notexample.com/x"));
        assert!(!e.bypasses("https://example.com.evil.test/x"));
    }

    #[test]
    fn route_follows_the_per_url_bypass_not_the_global_flag() {
        // The classifier's `proxied` input must be per-URL: with a proxy
        // configured, a loopback or noProxy-listed host still goes direct, and
        // blaming the proxy for its failures would send the operator to Clash
        // for a fault the proxy never touched.
        let proxied = egress_with(&[]);
        assert_eq!(
            proxied.route_for("https://api.commandcode.ai/x"),
            Route::ViaProxy
        );
        assert_eq!(
            proxied.route_for("http://127.0.0.1:8787/webui"),
            Route::Direct
        );
        assert_eq!(
            egress_with(&["example.com"]).route_for("https://example.com/x"),
            Route::Direct
        );
        assert_eq!(
            direct_egress().route_for("https://api.commandcode.ai/x"),
            Route::Direct
        );
    }

    #[test]
    fn the_registry_proxy_list_prefers_https_then_http_then_a_bare_host() {
        // Windows stores per-scheme entries as `https=a:1;http=b:2`, and the
        // order in the string is the user's, not a priority — so an `http`
        // entry that comes first must still lose to a later `https` one.
        assert_eq!(
            pick_https("http=10.0.0.1:8080;https=10.0.0.1:8443"),
            Some("https://10.0.0.1:8443".to_string())
        );
        assert_eq!(
            pick_https("http=10.0.0.1:8080;ftp=10.0.0.1:21"),
            Some("http://10.0.0.1:8080".to_string())
        );
        // A bare `host:port` applies to every scheme.
        assert_eq!(
            pick_https("10.0.0.1:7897"),
            Some("http://10.0.0.1:7897".to_string())
        );
        // Nothing usable: a blank value, and a list of only other schemes.
        assert_eq!(pick_https("   "), None);
        assert_eq!(pick_https("ftp=10.0.0.1:21"), None);
    }

    #[test]
    fn a_streak_of_proxy_faults_degrades_the_default_policy_to_direct() {
        // The production failure: a Clash node that accepts the CONNECT and then
        // closes the tunnel, so every attempt dies as `Reset` with
        // `tls connection init failed: unexpected end of file`. Before the
        // streak existed the proxy stayed selected forever.
        let e = egress_with(&[]);
        for _ in 1..PROXY_FAULT_LIMIT {
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
            assert!(!e.is_degraded(), "must not condemn on a partial streak");
            assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::ViaProxy);
        }
        e.report_attempt(Route::ViaProxy, Some(&TransportFault::ProxyFailed));
        assert!(e.is_degraded());
        assert!(!e.is_proxied());
        // Degraded means direct *everywhere*, including hosts that a fresh plan
        // would have proxied.
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::Direct);
    }

    #[test]
    fn one_reachable_attempt_clears_the_streak() {
        // A reset is ordinary noise on a live tunnel; only an unbroken run means
        // the proxy is gone. Reaching the upstream — even with an HTTP error,
        // which arrives here as `None` — is the proof that clears it.
        let e = egress_with(&[]);
        e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        e.report_attempt(Route::ViaProxy, None);
        e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        assert!(!e.is_degraded());
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::ViaProxy);
    }

    #[test]
    fn a_non_proxy_fault_is_evidence_the_tunnel_works() {
        // A header timeout means the TLS handshake completed and the request
        // reached upstream, so it cannot count toward condemning the proxy —
        // otherwise a slow upstream would silently switch the egress path.
        let e = egress_with(&[]);
        for _ in 0..PROXY_FAULT_LIMIT.saturating_mul(3) {
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::HeaderTimeout));
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::Dns));
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::ConnectTimeout));
        }
        assert!(!e.is_degraded());
    }

    #[test]
    fn an_explicit_proxy_is_never_silently_abandoned() {
        // `proxy: "http://..."` is an instruction: a dead proxy must surface as
        // errors, not be bypassed into looking like a flaky upstream.
        let e = pinned_egress();
        for _ in 0..PROXY_FAULT_LIMIT.saturating_mul(5) {
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        }
        assert!(!e.is_degraded());
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::ViaProxy);
    }

    #[test]
    fn a_direct_plan_has_nothing_to_degrade() {
        let e = direct_egress();
        for _ in 0..PROXY_FAULT_LIMIT.saturating_mul(5) {
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        }
        assert!(!e.is_degraded());
        assert!(!e.is_proxied());
    }

    /// Put a plan in the degraded state the way runtime traffic does.
    fn degrade(e: &Egress) {
        for _ in 0..PROXY_FAULT_LIMIT {
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        }
        assert!(e.is_degraded());
    }

    #[test]
    fn a_degraded_proxy_is_restored_after_a_successful_probe() {
        let e = planned(&[], true, false);
        degrade(&e);
        assert!(!e.is_proxied());
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::Direct);

        // A probe that still fails changes nothing: stay direct.
        assert!(!e.recover_if_healthy(false));
        assert!(e.is_degraded());
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::Direct);

        // The first healthy probe flips the route back; later ones are no-ops
        // so the caller logs the recovery exactly once.
        assert!(e.recover_if_healthy(true));
        assert!(!e.is_degraded());
        assert!(e.is_proxied());
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::ViaProxy);
        assert!(!e.recover_if_healthy(true), "only the flip reports true");
    }

    #[test]
    fn a_recovered_proxy_needs_a_fresh_streak_to_degrade_again() {
        let e = planned(&[], true, false);
        degrade(&e);
        assert!(e.recover_if_healthy(true));

        // The outage's streak must not carry over: one reset after recovery is
        // ordinary noise, not an immediate second fallback.
        e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        assert!(!e.is_degraded());
        for _ in 1..PROXY_FAULT_LIMIT {
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        }
        assert!(e.is_degraded(), "the next full streak degrades again");
    }

    #[test]
    fn the_recovery_switch_off_keeps_a_degraded_proxy_direct() {
        let e = planned(&[], false, false);
        degrade(&e);
        assert!(!e.recover_if_healthy(true), "the switch is off");
        assert!(e.is_degraded());
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::Direct);
    }

    #[test]
    fn a_pinned_or_direct_plan_is_never_recovered() {
        let pinned = pinned_egress();
        assert!(!pinned.recover_if_healthy(true));

        // Even a flag misplaced on a non-fallback plan must not make it start
        // proxying: `plan` only honours recovery on a degradable plan, and the
        // gate requires the fallback permission too.
        let misfit = plan(
            Some(ureq::Proxy::new(TEST_PROXY).unwrap()),
            Some(TEST_PROXY.into()),
            false,
            true,
            true,
            Vec::new(),
            String::new(),
        );
        assert!(!misfit.auto_recover);
        assert!(!misfit.recover_if_healthy(true));

        assert!(!direct_egress().recover_if_healthy(true));
    }

    #[test]
    fn a_proxy_that_failed_the_startup_probe_starts_degraded_and_can_recover() {
        // The other half of "the proxy went away": the system proxy is
        // configured but not yet up when ccproxy starts (Clash still booting).
        // With the switch on the plan keeps the proxy and starts degraded, so
        // the recovery thread can bring it back without a restart.
        let e = planned(&[], true, true);
        assert!(e.is_degraded());
        assert!(!e.is_proxied());
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::Direct);
        assert!(e.recover_if_healthy(true));
        assert_eq!(e.route_for("https://api.commandcode.ai/x"), Route::ViaProxy);
    }

    #[test]
    fn direct_route_attempts_neither_condemn_nor_clear_the_proxy() {
        // A loopback or `noProxy` host never traversed the proxy, so its
        // resets cannot build a streak — and its successes cannot erase one
        // built by proxied traffic either.
        let e = egress_with(&[]);
        for _ in 0..PROXY_FAULT_LIMIT.saturating_mul(5) {
            e.report_attempt(Route::Direct, Some(&TransportFault::Reset));
        }
        assert!(!e.is_degraded());

        e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        e.report_attempt(Route::Direct, None);
        e.report_attempt(Route::Direct, Some(&TransportFault::Reset));
        assert!(
            !e.is_degraded(),
            "direct-route traffic must not clear the streak"
        );
        e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
        assert!(e.is_degraded());
    }

    #[test]
    fn only_one_thread_reports_the_recovery_of_a_degraded_proxy() {
        use std::sync::{Arc, Barrier};
        let e = Arc::new(planned(&[], true, true));
        const THREADS: usize = 8;
        let barrier = Arc::new(Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let e = Arc::clone(&e);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    u32::from(e.recover_if_healthy(true))
                })
            })
            .collect();
        let winners: u32 = handles
            .into_iter()
            .map(|h| h.join().expect("recovery worker panicked"))
            .sum();
        assert_eq!(
            winners, 1,
            "recovery must be reported to exactly one caller"
        );
        assert_eq!(e.state(), (true, false));
    }

    #[test]
    fn repeated_degrade_and_recover_cycles_keep_the_state_machine_consistent() {
        let e = planned(&[], true, false);
        for cycle in 0..500 {
            assert_eq!(e.state(), (true, false), "cycle {cycle} start");
            degrade(&e);
            assert_eq!(e.state(), (false, true), "cycle {cycle} degraded");
            // The first probe may fail without changing the state or the streak.
            assert!(!e.recover_if_healthy(false));
            assert_eq!(e.state(), (false, true));
            assert!(e.recover_if_healthy(true), "cycle {cycle} recovers once");
            assert!(
                !e.recover_if_healthy(true),
                "cycle {cycle} recovers only once"
            );
            assert_eq!(e.state(), (true, false), "cycle {cycle} recovered");
            // Each cycle starts with a fresh streak.
            e.report_attempt(Route::ViaProxy, Some(&TransportFault::Reset));
            assert!(!e.is_degraded(), "cycle {cycle} needs a full streak again");
            // Clear the partial streak so the next cycle starts from zero.
            e.report_attempt(Route::ViaProxy, None);
        }
    }
}
