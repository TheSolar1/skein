//! Local HTTP gateway: open `http://NAME.skein.localhost:PORT/` in any browser to load a page from the Skein network.
//! Browsers resolve `*.localhost` to 127.0.0.1 on their own, so no proxy, DNS or admin rights are needed.
//!
//! Safety: every site gets its own origin (`NAME.skein.localhost`, or `<address in hex>.skein.localhost`), apart from the
//! panel on `localhost`, so a page can never read another site or the panel. When the gateway listens on loopback, any
//! other Host header is refused (DNS rebinding).
//!
//! Comfort: downloads are shared and cached for 10 minutes, so reloading a page does not cross the radio again, and a page
//! that comes slowly over the radio shows its progress instead of a blank tab.
use crate::identity::{hex_addr, parse_addr, parse_hex_addr, Addr};
use crate::node::{FetchError, Node};
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    Router,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const CACHE_TTL: Duration = Duration::from_secs(600);
const CACHE_BYTES: usize = 64 << 20;
/// A page still loading after this long shows a progress page (radio links).
const SHOW_PROGRESS_AFTER: Duration = Duration::from_secs(3);

type Outcome = Result<Bytes, (StatusCode, String)>;
type Key = (Addr, String);

struct Gw {
    node: Arc<Node>,
    port: u16,
    loopback: bool,
    cache: Mutex<HashMap<Key, (Instant, Bytes)>>,
    inflight: Mutex<HashMap<Key, watch::Receiver<Option<Outcome>>>>,
    /// Recent failures, so a progress page can tell what went wrong.
    failed: Mutex<HashMap<Key, (Instant, String)>>,
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "txt" | "md" => "text/plain; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "mp4" => "video/mp4",
        "mp3" => "audio/mpeg",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn status_of(e: &FetchError) -> StatusCode {
    match e {
        FetchError::NoRoute => StatusCode::BAD_GATEWAY,
        FetchError::NotFound => StatusCode::NOT_FOUND,
        FetchError::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        FetchError::Timeout => StatusCode::GATEWAY_TIMEOUT,
    }
}

/// `%20` and friends decoded (the node looks files up by their real name).
fn percent_decode(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (b[i], b.get(i + 1).and_then(|c| hex(*c)), b.get(i + 2).and_then(|c| hex(*c))) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).replace('\0', "")
}

/// The host without its port (`[::1]:8080` → `[::1]`).
fn host_only(h: &str) -> &str {
    match h.strip_prefix('[').and_then(|r| r.find(']')) {
        Some(end) => &h[..end + 2],
        None => h.split(':').next().unwrap_or(""),
    }
}

fn is_local(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]") || host.ends_with(".localhost")
}

/// A page the browser is opening (rather than an image or script inside one).
fn navigating(h: &HeaderMap) -> bool {
    match h.get("sec-fetch-mode").and_then(|v| v.to_str().ok()) {
        Some(m) => m == "navigate",
        None => h.get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|a| a.contains("text/html")),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn with_safety(mut r: Response) -> Response {
    let h = r.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    h.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    r
}

/// A small page in the panel's style.
fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'><title>{t}</title>\
<style>:root{{--bg:#f5f6f8;--card:#fff;--fg:#1c1e21;--mut:#65676b;--line:#e2e6ec;--ac:#4fa553}}@media (prefers-color-scheme:dark){{:root{{--bg:#0a0a0a;--card:#151515;--fg:#e6e6e6;--mut:#a3a3a3;--line:#2a2a2a;--ac:#43a047}}}}\
body{{margin:0;background:var(--bg);color:var(--fg);font:16px/1.5 system-ui,sans-serif}}main{{max-width:34rem;margin:12vh auto;padding:0 16px}}\
.card{{background:var(--card);border:1px solid var(--line);border-radius:12px;box-shadow:0 8px 32px rgba(0,0,0,.12);padding:1.2rem 1.3rem}}h1{{font-size:1.25rem;margin:0 0 .5rem}}\
.mut{{color:var(--mut);font-size:14px}}a{{color:var(--ac)}}progress{{width:100%;height:12px;accent-color:var(--ac)}}code{{font:13px ui-monospace,Consolas,monospace;word-break:break-all}}\
button{{font:inherit;font-weight:600;border:0;border-radius:8px;padding:.6rem 1rem;background:var(--ac);color:#fff;cursor:pointer}}</style></head><body><main><div class=card>{b}</div></main></body></html>",
        t = esc(title),
        b = body
    )
}

impl Gw {
    fn panel_url(&self) -> String {
        format!("http://localhost:{}/", self.port)
    }

    fn error(&self, navigate: bool, code: StatusCode, msg: &str) -> Response {
        if !navigate {
            return with_safety((code, msg.to_string()).into_response());
        }
        let body = format!("<h1>Cannot open this page</h1><p>{}.</p><p class=mut><a href='{}'>Open the node panel</a> to see which nodes and names it knows.</p>", esc(msg), self.panel_url());
        with_safety((code, Html(page("Skein", &body))).into_response())
    }

    /// The download of `path` from `addr`: from the cache, joined if already under way, or started in the background (it
    /// goes on even if the browser gives up, so a later reload finds it done).
    fn download(self: &Arc<Self>, addr: Addr, path: &str) -> watch::Receiver<Option<Outcome>> {
        let key = (addr, path.to_string());
        if let Some((t, body)) = self.cache.lock().unwrap().get(&key) {
            if t.elapsed() < CACHE_TTL {
                return watch::channel(Some(Ok(body.clone()))).1;
            }
        }
        let mut inflight = self.inflight.lock().unwrap();
        if let Some(rx) = inflight.get(&key) {
            return rx.clone();
        }
        let (tx, rx) = watch::channel(None);
        inflight.insert(key.clone(), rx.clone());
        self.failed.lock().unwrap().remove(&key);
        let gw = self.clone();
        tokio::spawn(async move {
            let outcome = gw.node.fetch(addr, &key.1).await.map(Bytes::from).map_err(|e| (status_of(&e), e.to_string()));
            match &outcome {
                Ok(body) => gw.remember(key.clone(), body.clone()),
                Err((_, e)) => {
                    let mut f = gw.failed.lock().unwrap();
                    f.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(60));
                    f.insert(key.clone(), (Instant::now(), e.clone()));
                }
            }
            let _ = tx.send(Some(outcome));
            gw.inflight.lock().unwrap().remove(&key);
        });
        rx
    }

    fn remember(&self, key: Key, body: Bytes) {
        let mut c = self.cache.lock().unwrap();
        c.retain(|_, (t, _)| t.elapsed() < CACHE_TTL);
        let mut total: usize = c.values().map(|(_, b)| b.len()).sum::<usize>() + body.len();
        while total > CACHE_BYTES {
            let Some(oldest) = c.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else { break };
            total -= c.remove(&oldest).map_or(0, |(_, b)| b.len());
        }
        if body.len() <= CACHE_BYTES {
            c.insert(key, (Instant::now(), body));
        }
    }

    async fn site(self: &Arc<Self>, addr: Addr, path: String, navigate: bool) -> Response {
        let mut rx = self.download(addr, &path);
        let wait = if navigate { SHOW_PROGRESS_AFTER } else { Duration::from_secs(4 * 3600) };
        let outcome = match tokio::time::timeout(wait, rx.wait_for(|v| v.is_some())).await {
            Ok(Ok(v)) => v.clone().unwrap(),
            Ok(Err(_)) => Err((StatusCode::BAD_GATEWAY, "the download stopped".into())),
            Err(_) => return self.progress_page(&path),
        };
        match outcome {
            Ok(body) => {
                let ct = content_type(if path.ends_with('/') { "index.html" } else { &path });
                let r = Response::builder()
                    .header(header::CONTENT_TYPE, ct)
                    .header(header::CACHE_CONTROL, "max-age=60")
                    .body(Body::from(body))
                    .unwrap();
                with_safety(r)
            }
            Err((code, msg)) => self.error(navigate, code, &msg),
        }
    }

    /// Shown while a page comes over the radio; it follows the download and reloads when the page is there.
    fn progress_page(&self, path: &str) -> Response {
        let body = format!(
            "<h1>Coming over the radio…</h1><p class=mut id=t>Waiting for the first packet.</p><progress id=p></progress>\
<p class=mut>A radio link carries about a hundred bytes per second; the page appears by itself when it is complete. You can close this tab: the download goes on, and the page stays ready for 10 minutes.</p>\
<p class=mut><a href='{panel}'>Node panel</a></p>\
<script>const P={path};async function t(){{let s;try{{s=await (await fetch('/.skein/progress?p='+encodeURIComponent(P),{{cache:'no-store'}})).json()}}catch(e){{return setTimeout(t,3000)}}\
const p=document.getElementById('p'),x=document.getElementById('t');if(s.done||s.gone)return location.reload();\
if(s.error){{x.textContent='Failed: '+s.error;p.remove();const b=document.createElement('button');b.textContent='Try again';b.onclick=()=>location.reload();x.after(b);return}}\
if(s.total){{p.max=s.total;p.value=s.got;x.textContent=s.got+' of '+s.total+' packets'}}setTimeout(t,2000)}}t()</script>",
            panel = self.panel_url(),
            path = serde_json::to_string(path).unwrap_or_default().replace('<', "\\u003c")
        );
        let r = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(page("Loading…", &body)))
            .unwrap();
        with_safety(r)
    }

    fn progress_json(&self, addr: Addr, path: String) -> Response {
        let key = (addr, path);
        let failed = self.failed.lock().unwrap().get(&key).map(|(_, e)| e.clone());
        let v = if self.cache.lock().unwrap().contains_key(&key) {
            serde_json::json!({"done": true})
        } else if let Some((got, total)) = self.node.progress(&key.0, &key.1) {
            serde_json::json!({"got": got, "total": total})
        } else if self.inflight.lock().unwrap().contains_key(&key) {
            serde_json::json!({"got": 0, "total": 0})
        } else if let Some(e) = failed {
            serde_json::json!({"error": e})
        } else {
            serde_json::json!({"gone": true})
        };
        with_safety(([(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], v.to_string()).into_response())
    }
}

async fn handle(State(gw): State<Arc<Gw>>, req: Request) -> Response {
    let host_port = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    let host = host_only(&host_port).to_string();
    if gw.loopback && !is_local(&host) {
        return with_safety((StatusCode::MISDIRECTED_REQUEST, "this gateway only answers for localhost").into_response());
    }
    let navigate = navigating(req.headers());
    let path = percent_decode(req.uri().path());
    if let Some(label) = host.strip_suffix(".skein.localhost") {
        let addr = match parse_hex_addr(label).or_else(|| gw.node.resolve(label)) {
            Some(a) => a,
            None => return gw.error(navigate, StatusCode::NOT_FOUND, &format!("{label}.skein is not known yet: the node may be offline, or its name has not reached you")),
        };
        if path == "/.skein/progress" {
            let p = req.uri().query().unwrap_or("").split('&').find_map(|kv| kv.strip_prefix("p=")).map(percent_decode).unwrap_or_default();
            return gw.progress_json(addr, p);
        }
        return gw.site(addr, path, navigate).await;
    }
    // Raw address: /_/5c1e:…/path. On localhost, give the site its own origin.
    if let Some(rest) = path.strip_prefix("/_/") {
        let (a, p) = rest.split_once('/').unwrap_or((rest, ""));
        let Some(addr) = parse_addr(a).or_else(|| parse_hex_addr(a)) else {
            return gw.error(navigate, StatusCode::BAD_REQUEST, "that is not a Skein address (5c1e:…)");
        };
        if is_local(&host) {
            let to = format!("http://{}.skein.localhost:{}/{}", hex_addr(&addr), gw.port, p);
            return with_safety((StatusCode::FOUND, [(header::LOCATION, to)]).into_response());
        }
        return gw.site(addr, format!("/{p}"), navigate).await;
    }
    panel(&gw.node, &path)
}

const PANEL: &str = include_str!("panel.html");

fn panel(node: &Node, path: &str) -> Response {
    if path == "/_status.json" {
        let s = node.status().to_string();
        return with_safety(([(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], s).into_response());
    }
    let mut r = Html(PANEL).into_response();
    let h = r.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src data:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'".parse().unwrap(),
    );
    with_safety(r)
}

/// Serve the gateway on `listen` (normally 127.0.0.1:8080).
pub async fn serve(node: Arc<Node>, listen: SocketAddr) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let port = listener.local_addr()?.port();
    let gw = Arc::new(Gw {
        node,
        port,
        loopback: listen.ip().is_loopback(),
        cache: Default::default(),
        inflight: Default::default(),
        failed: Default::default(),
    });
    axum::serve(listener, Router::new().fallback(handle).with_state(gw)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(percent_decode("/my%20file.txt"), "/my file.txt");
        assert_eq!(percent_decode("/a%2e%2e%2fb%zz"), "/a../b%zz");
        assert_eq!(host_only("[::1]:8080"), "[::1]");
        assert_eq!(host_only("hello.skein.localhost:8080"), "hello.skein.localhost");
        assert!(is_local("hello.skein.localhost") && is_local("127.0.0.1") && !is_local("evil.example"));
    }
}
