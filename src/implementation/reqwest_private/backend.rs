use std::borrow::Cow;
use std::ffi::c_uint;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use reqwest::{Client, Url};
use varnish::vcl::{
    Backend, BodyState, Buffer, Ctx, Event, LogTag, Probe, Request as ProbeRequest, StrOrBytes,
    VclBackend, VclError, VclResponse, VclResult, log,
};

use super::vcl_client::BgThread;

/// State shared between the backend and its probe task. The task owns an
/// `Arc` clone, so it never borrows from `ProbeState` and stays sound even if
/// it is still polling when the backend is freed (`abort()` is asynchronous).
struct ProbeShared {
    health: Mutex<Health>,
}

/// The probe history and the time the health it yields last flipped. They sit
/// under one lock so `probe()` can never pair one health with the timestamp of
/// another.
///
/// `generation` is under that lock too: `reset()` bumps it, and a probe task
/// can only record results for the generation it was spawned in. `abort()`
/// doesn't wait for the task, which may be past its last `.await` and about
/// to record; without the check, that stale result would land on top of the
/// reset.
#[derive(Clone, Copy)]
struct Health {
    bitmap: u64,
    changed: SystemTime,
    /// average response time of the good probes, and the number of them
    /// (capped at 4) it is smoothed over
    avg: f64,
    avg_rate: f64,
    generation: u64,
}

/// What a probe result did to the health.
struct Recorded {
    bitmap: u64,
    healthy: bool,
    flipped: bool,
    avg: f64,
}

impl ProbeShared {
    fn health(&self) -> Health {
        *self.health.lock().expect("health mutex poisoned")
    }

    /// Record a probe result (`Some(response time)` for a good probe, `None`
    /// for a failed one), moving `changed` to `now` if the health flipped.
    ///
    /// Returns `None`, leaving everything untouched, if `reset()` ran since
    /// `generation` was read: the result belongs to a probe task that was
    /// aborted, and must not be published.
    fn record(
        &self,
        generation: u64,
        rtt: Option<f64>,
        threshold: u32,
        window: u32,
        now: SystemTime,
    ) -> Option<Recorded> {
        let mut health = self.health.lock().expect("health mutex poisoned");
        if health.generation != generation {
            return None;
        }
        let (bitmap, healthy, flipped) =
            update_health(health.bitmap, threshold, window, rtt.is_some());
        health.bitmap = bitmap;
        if flipped {
            health.changed = now;
        }
        if let Some(rtt) = rtt {
            if health.avg_rate < 4.0 {
                health.avg_rate += 1.0;
            }
            health.avg += (rtt - health.avg) / health.avg_rate;
        }
        Some(Recorded {
            bitmap,
            healthy,
            flipped,
            avg: health.avg,
        })
    }

    /// Forget the probe history and start over from `spec.initial` good
    /// probes, like `vbp_reset()` does for native backends when they are
    /// created and on every warm/cold transition. `changed` moves to `now`
    /// if that flips the health.
    ///
    /// This starts a new generation: a probe task spawned before the reset
    /// can no longer record anything (see `record()`).
    fn reset(&self, spec: &Probe, now: SystemTime) {
        let bitmap = initial_bitmap(spec.initial);
        let mut health = self.health.lock().expect("health mutex poisoned");
        if is_healthy(health.bitmap, spec.window, spec.threshold)
            != is_healthy(bitmap, spec.window, spec.threshold)
        {
            health.changed = now;
        }
        health.bitmap = bitmap;
        health.avg = 0_f64;
        health.avg_rate = 0_f64;
        health.generation += 1;
    }
}

pub struct ProbeState {
    spec: Probe,
    shared: Arc<ProbeShared>,
    url: Url,
    join_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    client: Client,
}
#[allow(non_camel_case_types)]
pub struct client {
    pub name: String,
    pub be: Backend<VCLBackend, BackendResp>,
}

pub struct VCLBackend {
    pub name: String,
    pub bgt: *const BgThread,
    pub client: Client,
    pub blocking_client: reqwest::blocking::Client,
    pub probe_state: Option<ProbeState>,
    pub https: bool,
    pub base_url: Option<String>,
}

/// Turn `bereq.url` into a string reqwest can parse. Varnish doesn't require
/// the URL to be UTF-8, so valid runs are kept verbatim and every byte of an
/// invalid sequence is percent-encoded. Existing `%` escapes are left alone,
/// so an already-encoded URL goes through unchanged.
fn url_bytes_to_string(bytes: &[u8]) -> Cow<'_, str> {
    let mut chunks = bytes.utf8_chunks();
    let Some(first) = chunks.next() else {
        return Cow::Borrowed("");
    };
    if first.invalid().is_empty() {
        return Cow::Borrowed(first.valid());
    }
    let mut out = String::with_capacity(bytes.len() + 2 * first.invalid().len());
    for chunk in std::iter::once(first).chain(chunks) {
        out.push_str(chunk.valid());
        for b in chunk.invalid() {
            let _ = write!(out, "%{b:02X}");
        }
    }
    Cow::Owned(out)
}

#[allow(clippy::extra_unused_lifetimes)]
impl<'a> VclBackend<BackendResp> for VCLBackend {
    fn get_response(&self, ctx: &mut Ctx<'_>) -> VclResult<Option<BackendResp>> {
        if !self.probe(ctx).0 {
            return Err("unhealthy".into());
        }

        let bereq = ctx.http_bereq.as_ref().unwrap();

        let sob = bereq.url().expect("bereq.url is always set during a fetch");
        let bereq_url = url_bytes_to_string(sob.as_ref());

        let url = if let Some(base_url) = &self.base_url {
            // if the client has a base_url, prepend it to bereq.url
            format!("{base_url}{bereq_url}")
        } else if bereq_url.starts_with('/') {
            // otherwise, if bereq.url looks like a path, try to find a host to build a full URL
            if let Some(host) = bereq.header("host") {
                // Only checked here: with a base_url, the Host header doesn't
                // take part in the URL and is forwarded below as raw bytes,
                // like every other header
                let StrOrBytes::Utf8(host_str) = host else {
                    return Err("bereq.http.host isn't valid UTF-8".into());
                };
                format!(
                    "{}://{}{}",
                    if self.https { "https" } else { "http" },
                    host_str,
                    bereq_url
                )
            } else {
                return Err("no host found (reqwest.client doesn't have a base_url, bereq.url doesn't specify a host and bereq.http.host is unset)".into());
            }
        } else {
            // else use bereq.url as-is
            bereq_url.into_owned()
        };

        let method = bereq
            .method()
            .expect("bereq.method is always set during a fetch");
        let method = reqwest::Method::from_bytes(method.as_ref())
            .map_err(|e| VclError::new(e.to_string()))?;
        let headers: Vec<(String, Vec<u8>)> = bereq
            .into_iter()
            .map(|(k, v)| (k.into(), v.as_ref().to_owned()))
            .collect();

        let mut body: Option<Vec<u8>> = None;

        if ctx.req_body_state()? != BodyState::None {
            let mut body_vec = Vec::new();
            ctx.req_body(&mut body_vec)?;
            body = Some(body_vec);
        }

        let mut rb = self.blocking_client.request(method, url);
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        if let Some(body) = body {
            rb = rb.body(body);
        }
        let resp = rb.send().map_err(|e| VclError::new(e.to_string()))?;

        let beresp = ctx.http_beresp.as_mut().unwrap();
        beresp.set_status(resp.status().as_u16());
        beresp.set_proto("HTTP/1.1")?;
        // TODO: a value with obs-text fails the fetch, as set_header() only
        // takes UTF-8 (https://github.com/varnish-rs/varnish-rs/issues/342)
        for (k, v) in resp.headers() {
            beresp.set_header(
                k.as_str(),
                v.to_str().map_err(|e| VclError::new(e.to_string()))?,
            )?;
        }
        let content_length = resp
            .content_length()
            .map(|s| {
                usize::try_from(s)
                    .map_err(|e| VclError::new(format!("invalid content-length ({s}): {e}")))
            })
            .transpose()?;
        Ok(Some(BackendResp {
            resp,
            content_length,
        }))
    }

    fn probe(&self, _ctx: &mut Ctx<'_>) -> (bool, SystemTime) {
        let Some(ref probe_state) = self.probe_state else {
            return (true, SystemTime::UNIX_EPOCH);
        };

        assert!(probe_state.spec.window <= 64);

        let health = probe_state.shared.health();
        (
            is_healthy(
                health.bitmap,
                probe_state.spec.window,
                probe_state.spec.threshold,
            ),
            health.changed,
        )
    }

    fn event(&self, event: Event) {
        // nothing to do
        let Some(ref probe_state) = self.probe_state else {
            return;
        };

        // SAFETY: the `BgThread` lives in the VCL's `shared_per_vcl` priv,
        // which outlives every backend of that VCL.
        let bgt = unsafe { &*self.bgt };
        // Varnish alternates Warm and Cold events for a backend, so Warm never
        // finds a running task and aborting an old handle there is purely
        // defensive.
        match event {
            // start the probing loop
            Event::Warm => {
                probe_state
                    .shared
                    .reset(&probe_state.spec, SystemTime::now());
                let handle = spawn_probe(bgt.rt.handle(), probe_state, self.name.clone(), |msg| {
                    log(LogTag::BackendHealth, msg);
                });
                let old = probe_state
                    .join_handle
                    .lock()
                    .expect("join_handle mutex poisoned")
                    .replace(handle);
                if let Some(old) = old {
                    old.abort();
                }
            }
            Event::Cold => {
                let handle = probe_state
                    .join_handle
                    .lock()
                    .expect("join_handle mutex poisoned")
                    .take();
                if let Some(handle) = handle {
                    handle.abort();
                }
                probe_state
                    .shared
                    .reset(&probe_state.spec, SystemTime::now());
            }
            _ => {}
        }
    }

    fn report(&self, _ctx: &mut Ctx<'_>, vsb: &mut Buffer<'_>) {
        let Some(ProbeState {
            shared,
            spec: Probe {
                window, threshold, ..
            },
            ..
        }) = self.probe_state.as_ref()
        else {
            return;
        };
        let bitmap = shared.health().bitmap;
        vsb.write(&format!(
            "{}/{}\t{}",
            good_probes(bitmap, *window),
            window,
            if is_healthy(bitmap, *window, *threshold) {
                "healthy"
            } else {
                "sick"
            }
        ))
        .expect("vsb buffer full");
    }

    fn report_details(&self, ctx: &mut Ctx<'_>, vsb: &mut Buffer<'_>) {
        let Some(ProbeState {
            shared,
            spec: Probe {
                window, threshold, ..
            },
            ..
        }) = self.probe_state.as_ref()
        else {
            let state = if self.probe(ctx).0 { "healthy" } else { "sick" };
            vsb.write(&"0/0\t").expect("vsb buffer full");
            vsb.write(&state).expect("vsb buffer full");
            return;
        };
        let Health { bitmap, avg, .. } = shared.health();
        let window = *window;
        let threshold = *threshold;
        let mut s = format!(
            "
 Current states  good: {:2} threshold: {:2} window: {:2}
  Average response time of good probes: {:.06}
  Oldest ================================================== Newest
  ",
            good_probes(bitmap, window),
            threshold,
            window,
            avg
        );
        for i in 0..64 {
            s += if bitmap.wrapping_shr(63 - i) & 1 == 1 {
                "H"
            } else {
                "-"
            };
        }
        vsb.write(&s).expect("vsb buffer full");
    }

    fn report_json(&self, _ctx: &mut Ctx<'_>, vsb: &mut Buffer<'_>) {
        let Some(ProbeState {
            shared,
            spec: Probe {
                window, threshold, ..
            },
            ..
        }) = self.probe_state.as_ref()
        else {
            vsb.write(&"[]").expect("vsb buffer full");
            return;
        };
        let bitmap = shared.health().bitmap;
        vsb.write(&format!(
            "[{}, {}, \"{}\"]",
            good_probes(bitmap, *window),
            window,
            if is_healthy(bitmap, *window, *threshold) {
                "healthy"
            } else {
                "sick"
            }
        ))
        .expect("vsb buffer full");
    }

    fn report_details_json(&self, ctx: &mut Ctx<'_>, vsb: &mut Buffer<'_>) {
        let Some(ref probe_state) = self.probe_state else {
            let state = if self.probe(ctx).0 { "healthy" } else { "sick" };
            vsb.write(&"[0, 0, \"").expect("vsb buffer full");
            vsb.write(&state).expect("vsb buffer full");
            vsb.write(&"\"],").expect("vsb buffer full");
            return;
        };
        // TODO: talk to upstream, we shouldn't have to add the comma
        let msg = serde_json::to_string(&probe_state.spec)
            .expect("probe spec serialization failed")
            + ",\n";
        vsb.write(&msg).expect("vsb buffer full");
    }
}

pub struct BackendResp {
    pub resp: reqwest::blocking::Response,
    pub content_length: Option<usize>,
}

impl VclResponse for BackendResp {
    fn read(&mut self, buf: &mut [u8]) -> VclResult<usize> {
        use std::io::Read;
        self.resp
            .read(buf)
            .map_err(|e| VclError::new(e.to_string()))
    }

    fn len(&self) -> Option<usize> {
        self.content_length
    }
}

/// The bitmap `initial` good probes yield.
fn initial_bitmap(initial: u32) -> u64 {
    if initial >= 64 {
        u64::MAX
    } else {
        (1_u64 << initial) - 1
    }
}

fn good_probes(bitmap: u64, window: u32) -> u32 {
    bitmap.wrapping_shl(64_u32 - window).count_ones()
}

fn is_healthy(bitmap: u64, window: u32, threshold: u32) -> bool {
    good_probes(bitmap, window) >= threshold
}

fn update_health(
    mut bitmap: u64,
    threshold: u32,
    window: u32,
    probe_ok: bool,
) -> (u64, bool, bool) {
    let old_health = is_healthy(bitmap, window, threshold);
    let new_bit = u64::from(probe_ok);
    bitmap = bitmap.wrapping_shl(1) | new_bit;
    let new_health = is_healthy(bitmap, window, threshold);
    (bitmap, new_health, new_health != old_health)
}

/// Spawn the probing loop on `rt`. The task only owns copies of what it needs
/// (notably an `Arc` clone of `probe_state.shared`) and borrows nothing from
/// `probe_state`, so nothing it touches can be freed under it. `log_health`
/// receives each `BackendHealth` line (a parameter so unit tests can run
/// without varnishd's `VSL`).
fn spawn_probe<F>(
    rt: &tokio::runtime::Handle,
    probe_state: &ProbeState,
    name: String,
    log_health: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(String) + Send + 'static,
{
    let spec = probe_state.spec.clone();
    let url = probe_state.url.clone();
    let shared = Arc::clone(&probe_state.shared);
    let client = probe_state.client.clone();
    // `event()` resets before it spawns, so this is the generation the task
    // belongs to
    let generation = shared.health().generation;
    rt.spawn(async move {
        loop {
            let msg;
            let start = Instant::now();
            let rtt = match client.get(url.clone()).send().await {
                Err(e) => {
                    msg = format!("Error: {e}");
                    None
                }
                Ok(resp) if u32::from(resp.status().as_u16()) == spec.exp_status => {
                    msg = format!("Success: {}", resp.status().as_u16());
                    Some(start.elapsed().as_secs_f64())
                }
                Ok(resp) => {
                    msg = format!(
                        "Error: expected {} status, got {}",
                        spec.exp_status,
                        resp.status().as_u16()
                    );
                    None
                }
            };
            // Publish the new state before logging it, so that whoever waits
            // on the BackendHealth line observes the matching health.
            let Some(recorded) = shared.record(
                generation,
                rtt,
                spec.threshold,
                spec.window,
                SystemTime::now(),
            ) else {
                // the probe was reset under us: this task was aborted, and
                // its result is nobody's business anymore
                return;
            };
            log_health(format!(
                "{} {} {} {} {} {} {} {} {} {}",
                name,
                if recorded.flipped { "Went" } else { "Still" },
                if recorded.healthy { "healthy" } else { "sick" },
                "UNIMPLEMENTED",
                good_probes(recorded.bitmap, spec.window),
                spec.threshold,
                spec.window,
                rtt.unwrap_or(0_f64),
                recorded.avg,
                msg
            ));
            tokio::time::sleep(spec.interval).await;
        }
    })
}

/// Fill in the unset fields of `probe`, exactly like `vbp_set_defaults()`
/// does for native backends: VCC leaves unset fields at 0, except
/// `initial`, which it sets to `c_uint::MAX` (`~0U`) so that an explicit 0
/// stays 0.
fn set_probe_defaults(probe: &mut Probe) {
    if probe.timeout.is_zero() {
        probe.timeout = Duration::from_secs(2);
    }
    if probe.interval.is_zero() {
        probe.interval = Duration::from_secs(5);
    }
    if probe.window == 0 {
        probe.window = 8;
    }
    if probe.threshold == 0 {
        probe.threshold = 3;
    }
    if probe.exp_status == 0 {
        probe.exp_status = 200;
    }
    if probe.initial == c_uint::MAX {
        probe.initial = probe.threshold - 1;
    }
    probe.initial = std::cmp::min(probe.initial, probe.threshold);
}

/// `builder` carries the client's connection settings (proxies,
/// `connect_timeout`, certificate checks); the probe timeout is added here,
/// once the probe defaults are applied.
pub fn build_probe_state(
    mut probe: Probe,
    base_url: Option<&str>,
    builder: reqwest::ClientBuilder,
) -> Result<ProbeState, VclError> {
    set_probe_defaults(&mut probe);
    let spec_url = match probe.request {
        ProbeRequest::Url(ref u) => u,
        ProbeRequest::Text(_) => {
            return Err(VclError::new("can't use a probe without .url".to_string()));
        }
    };
    let url = if let Some(base_url) = base_url {
        let full_url = format!("{base_url}{spec_url}");
        Url::parse(&full_url)
            .map_err(|e| VclError::new(format!("problem with probe endpoint {full_url} ({e})")))?
    } else if spec_url.starts_with('/') {
        return Err(VclError::new(
            "client has no .base_url, and the probe doesn't have a fully-qualified URL as .url"
                .to_string(),
        ));
    } else {
        Url::parse(spec_url)
            .map_err(|e| VclError::new(format!("probe endpoint {spec_url} ({e})")))?
    };
    let client = builder
        .timeout(probe.timeout)
        // Like native probes, open a fresh connection for every probe, so
        // `connect_timeout` applies each time and a probe can't succeed on a
        // stale pooled connection.
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| VclError::new(format!("couldn't build the probe client ({e})")))?;
    // seeded here rather than by the probe task, so the backend has its
    // initial health before the VCL is warm
    let bitmap = initial_bitmap(probe.initial);
    Ok(ProbeState {
        spec: probe,
        shared: Arc::new(ProbeShared {
            health: Mutex::new(Health {
                bitmap,
                changed: SystemTime::now(),
                avg: 0_f64,
                avg_rate: 0_f64,
                generation: 0,
            }),
        }),
        join_handle: Mutex::new(None),
        url,
        client,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_bytes_to_string_encodes_invalid_utf8() {
        // valid UTF-8 (including existing escapes and multibyte chars) is
        // borrowed as-is
        assert!(matches!(
            url_bytes_to_string(b"/a%41b"),
            Cow::Borrowed("/a%41b")
        ));
        assert!(matches!(
            url_bytes_to_string("/\u{e9}\u{20ac}".as_bytes()),
            Cow::Borrowed("/\u{e9}\u{20ac}")
        ));
        assert!(matches!(url_bytes_to_string(b""), Cow::Borrowed("")));
        // an invalid byte right at the start (empty first valid run)
        assert_eq!(url_bytes_to_string(b"\xff/a"), "%FF/a");
        // a lone invalid byte
        assert_eq!(url_bytes_to_string(b"/\xff"), "/%FF");
        // a truncated sequence: every byte is encoded, the rest is kept
        assert_eq!(url_bytes_to_string(b"/\xe2\x82?a=1"), "/%E2%82?a=1");
        // an existing escape next to an invalid byte is left alone
        assert_eq!(url_bytes_to_string(b"/%41\xfe%42"), "/%41%FE%42");
        // valid multibyte runs around invalid bytes stay verbatim
        assert_eq!(
            url_bytes_to_string(b"/\xc3\xa9\x80\xe2\x82\xac"),
            "/\u{e9}%80\u{20ac}"
        );
    }

    // Guard, not a fail-before test: the old code could not even express this
    // (the task borrowed `ProbeState` fields for 'static). It checks that the
    // probe task holds no state beyond its own `Arc` clone, which it drops once
    // cancelled, so freeing the backend after Cold can't leave the task with a
    // dangling reference.
    #[test]
    fn aborted_probe_task_releases_shared_state() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        // closed local port, so each poll fails fast
        let probe = Probe {
            request: ProbeRequest::Url("http://127.0.0.1:1/probe".to_string()),
            timeout: Duration::from_secs(1),
            interval: Duration::from_millis(10),
            exp_status: 200,
            window: 8,
            threshold: 3,
            initial: 2,
        };
        let state = build_probe_state(probe, None, reqwest::ClientBuilder::new()).unwrap();
        let handle = spawn_probe(rt.handle(), &state, "test".to_string(), |_| {});
        assert_eq!(Arc::strong_count(&state.shared), 2);
        // let the task run a few iterations
        std::thread::sleep(Duration::from_millis(50));
        handle.abort();
        let err = rt.block_on(handle).unwrap_err();
        assert!(err.is_cancelled());
        assert_eq!(Arc::strong_count(&state.shared), 1);
    }

    #[test]
    fn update_health_reports_flips() {
        // window 3, threshold 2: 0b1 is sick, one good probe makes it
        // healthy (bits past the window are kept, but not counted)
        assert_eq!(update_health(0b1, 2, 3, true), (0b11, true, true));
        assert_eq!(update_health(0b11, 2, 3, true), (0b111, true, false));
        assert_eq!(update_health(0b111, 2, 3, false), (0b1110, true, false));
        assert_eq!(update_health(0b1110, 2, 3, false), (0b11100, false, true));
        assert_eq!(
            update_health(0b11100, 2, 3, false),
            (0b11_1000, false, false)
        );
    }

    // The flip to healthy must be logged as "Went healthy", with the new
    // state already visible and `changed` updated.
    #[test]
    fn probe_flip_is_published_before_logging() {
        use std::io::{Read, Write};
        use std::sync::mpsc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // the interval is 60s, so there is exactly one probe to answer
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0_u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });

        let rt = tokio::runtime::Runtime::new().unwrap();
        let probe = Probe {
            request: ProbeRequest::Url(format!("http://{addr}/probe")),
            timeout: Duration::from_secs(5),
            interval: Duration::from_secs(60),
            exp_status: 200,
            window: 3,
            threshold: 2,
            initial: 1,
        };
        // no_proxy: the probe must hit the listener whatever the environment
        let builder = reqwest::ClientBuilder::new().no_proxy();
        let state = build_probe_state(probe, None, builder).unwrap();
        // a creation time no clock can give, so `changed` must differ from it
        // once the flip is recorded, even if the wall clock steps back
        state.shared.health.lock().unwrap().changed = SystemTime::UNIX_EPOCH;
        let shared = Arc::clone(&state.shared);
        let (tx, rx) = mpsc::channel();
        let handle = spawn_probe(rt.handle(), &state, "test".to_string(), move |msg| {
            let health = shared.health();
            tx.send((msg, health.bitmap, health.changed)).unwrap();
        });
        let (msg, bitmap, changed) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        handle.abort();
        // check the line first: if the probe failed without reaching the
        // server, joining it would block on accept() forever
        assert!(msg.starts_with("test Went healthy "), "{msg}");
        assert_eq!(bitmap, 0b11);
        assert_ne!(changed, SystemTime::UNIX_EPOCH);
        server.join().unwrap();
    }

    // Readers racing a flapping probe must always get a health and the time
    // of its own last flip: the writer stamps flips to healthy with an even
    // second and flips to sick with an odd one.
    #[test]
    fn probe_health_and_changed_are_consistent() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicBool, Ordering};

        // window 1, threshold 1: every result flips the health
        let shared = Arc::new(ProbeShared {
            health: Mutex::new(Health {
                bitmap: 0,
                changed: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
                avg: 0_f64,
                avg_rate: 0_f64,
                generation: 0,
            }),
        });
        let done = Arc::new(AtomicBool::new(false));
        // make the writer wait for the reader, so their loops overlap
        let started = Arc::new(Barrier::new(2));
        let reader = {
            let shared = Arc::clone(&shared);
            let done = Arc::clone(&done);
            let started = Arc::clone(&started);
            std::thread::spawn(move || {
                let mut reads = 0_u64;
                started.wait();
                // read at least once, even if the writer is already done
                loop {
                    let health = shared.health();
                    let secs = health
                        .changed
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_secs();
                    assert_eq!(is_healthy(health.bitmap, 1, 1), secs.is_multiple_of(2));
                    reads += 1;
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                }
                reads
            })
        };
        started.wait();
        for i in 0..200_000_u64 {
            let ok = i % 2 == 0;
            let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2 * i + u64::from(!ok));
            let recorded = shared.record(0, ok.then_some(0.0), 1, 1, now).unwrap();
            assert!(recorded.flipped);
            assert_eq!(recorded.healthy, ok);
        }
        done.store(true, Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0);
    }

    fn seeded_probe() -> Probe {
        Probe {
            request: ProbeRequest::Url("http://127.0.0.1:1/probe".to_string()),
            timeout: Duration::from_secs(1),
            interval: Duration::from_secs(60),
            exp_status: 200,
            window: 8,
            threshold: 3,
            initial: 3,
        }
    }

    #[test]
    fn initial_bitmap_sets_initial_low_bits() {
        assert_eq!(initial_bitmap(0), 0);
        assert_eq!(initial_bitmap(3), 0b111);
        assert_eq!(initial_bitmap(63), u64::MAX >> 1);
        assert_eq!(initial_bitmap(64), u64::MAX);
        assert_eq!(initial_bitmap(65), u64::MAX);
    }

    // Like a native backend, the client must have its .initial health as
    // soon as it is created, without waiting for the probe task (which only
    // starts once the VCL is warm).
    #[test]
    fn probe_state_is_seeded_on_creation() {
        let state = build_probe_state(seeded_probe(), None, reqwest::ClientBuilder::new()).unwrap();
        let bitmap = state.shared.health().bitmap;
        assert_eq!(bitmap, 0b111);
        assert!(is_healthy(bitmap, 8, 3));
    }

    // Warm and Cold start over from .initial (see vbp_reset), moving
    // `changed` only if that flips the health.
    #[test]
    fn reset_restores_initial_health() {
        let state = build_probe_state(seeded_probe(), None, reqwest::ClientBuilder::new()).unwrap();
        let shared = &state.shared;
        let t0 = SystemTime::UNIX_EPOCH;
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);
        let changed = || shared.health().changed;
        // a sick history, as if the initial good probes had been pushed out
        // of the window by failures
        *shared.health.lock().unwrap() = Health {
            bitmap: 0,
            changed: t0,
            avg: 1.5,
            avg_rate: 4.0,
            generation: 0,
        };

        shared.reset(&state.spec, t1);
        assert_eq!(shared.health().bitmap, 0b111);
        assert_eq!(changed(), t1);
        assert_eq!(shared.health().avg.to_bits(), 0_f64.to_bits());
        assert_eq!(shared.health().avg_rate.to_bits(), 0_f64.to_bits());

        // already healthy: no flip, `changed` stays
        shared.reset(&state.spec, t2);
        assert_eq!(changed(), t1);
    }

    // `abort()` doesn't wait for the probe task: one that is past its last
    // `.await` when Warm/Cold resets the probe still gets to record its
    // result. It must not land on top of the reset.
    #[test]
    fn stale_probe_result_is_dropped_after_reset() {
        let state = build_probe_state(seeded_probe(), None, reqwest::ClientBuilder::new()).unwrap();
        let shared = &state.shared;
        let t0 = SystemTime::UNIX_EPOCH;
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);

        // what the task reads when it is spawned
        let generation = shared.health().generation;
        let recorded = shared.record(generation, Some(0.5), 3, 8, t0).unwrap();
        assert_eq!(recorded.bitmap, 0b1111);
        assert_eq!(recorded.avg.to_bits(), 0.5_f64.to_bits());

        // Cold: the task is aborted, and the probe reset
        shared.reset(&state.spec, t1);
        let after_reset = shared.health();
        assert_eq!(after_reset.bitmap, 0b111);
        assert_ne!(after_reset.generation, generation);

        // neither a failed nor a good stale result changes anything
        assert!(shared.record(generation, None, 3, 8, t2).is_none());
        assert!(shared.record(generation, Some(1.5), 3, 8, t2).is_none());
        let health = shared.health();
        assert_eq!(health.bitmap, 0b111);
        assert_eq!(health.changed, after_reset.changed);
        assert_eq!(health.avg.to_bits(), 0_f64.to_bits());
        assert_eq!(health.avg_rate.to_bits(), 0_f64.to_bits());

        // the task spawned by the next Warm records normally
        let recorded = shared
            .record(after_reset.generation, None, 3, 8, t2)
            .unwrap();
        assert_eq!(recorded.bitmap, 0b1110);
    }

    fn unset_probe() -> Probe {
        // what VCC emits for a probe with only .url set
        Probe {
            request: ProbeRequest::Url("/".to_string()),
            timeout: Duration::ZERO,
            interval: Duration::ZERO,
            exp_status: 0,
            window: 0,
            threshold: 0,
            initial: c_uint::MAX,
        }
    }

    #[test]
    fn probe_defaults_match_native() {
        let mut probe = unset_probe();
        set_probe_defaults(&mut probe);
        assert_eq!(probe.timeout, Duration::from_secs(2));
        assert_eq!(probe.interval, Duration::from_secs(5));
        assert_eq!(probe.window, 8);
        assert_eq!(probe.threshold, 3);
        assert_eq!(probe.exp_status, 200);
        // unset: one good probe short of the threshold
        assert_eq!(probe.initial, 2);

        // unset .initial follows an explicit .threshold
        let mut probe = unset_probe();
        probe.window = 10;
        probe.threshold = 5;
        set_probe_defaults(&mut probe);
        assert_eq!(probe.initial, 4);
    }

    #[test]
    fn probe_explicit_initial_is_kept() {
        // an explicit 0 is not "unset"
        let mut probe = unset_probe();
        probe.initial = 0;
        set_probe_defaults(&mut probe);
        assert_eq!(probe.initial, 0);

        let mut probe = unset_probe();
        probe.initial = 1;
        set_probe_defaults(&mut probe);
        assert_eq!(probe.initial, 1);

        // but it is capped at the threshold
        let mut probe = unset_probe();
        probe.initial = 7;
        set_probe_defaults(&mut probe);
        assert_eq!(probe.initial, 3);
    }
}
