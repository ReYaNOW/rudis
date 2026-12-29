# linkd: non-TLS Rust runtime stack, verified facts

Verified 2026-11-14 against crate sources in `~/.local/share/cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`
(below `$R/`), toolchain `rustc 1.95.0 (59807616e 2026-04-14)`, kernel `7.3.3-1-cachyos`.
Probe project: `/tmp/rlaude-rt-facts.Dg5f8N/probe` (`src/main.rs`, run logs `run-*.log`). Every "live" line
below is output of that probe (release build, current_thread runtime unless stated).

| Purpose | Crate | Version | Features |
|---|---|---|---|
| async runtime | tokio | 1.54.1 | `rt, net, time, macros, io-util, signal, sync` (+`fs` if needed; no `rt-multi-thread`) |
| HTTP server on unix socket | axum | 0.8.9 | `default-features = false`, `http1, json, tokio` |
| HTTP client (CLI, mod mock, FCM) | reqwest | 0.13.5 | `default-features = false`, `json, rustls` |
| pidfd | rustix | 1.1.6 | `process` |
| D-Bus | zbus | 6.3.0 | `default-features = false`, `tokio, proxy, service` |
| JWT RS256 | jsonwebtoken | 12.0.0 | `default-features = false`, `use_pem, aws_lc_rs` |
| TLS (shared with phone server) | rustls / tokio-rustls | 0.23.46 / 0.26.6 | default (provider aws-lc-rs 1.19.0) |
| reflink or copy | reflink-copy | 0.1.32 | default |
| flock | std `File::lock` | Rust 1.89+ (have 1.95) | - |
| QR in terminal | qrcode | 0.14.1 | `default-features = false` |
| serde | serde | 1.0.229 | `derive` |
| JSON | serde_json | 1.0.154 | - |
| TOML | toml | 1.2.1 (`1.2.1+spec-1.1.0`) | - |
| base64 | base64 | 0.23.1 | - |
| CLI args | clap | 4.6.7 | `derive` (optional, see 9) |

No `hyper`/`hyper-util` direct dependency is needed: axum serves, reqwest connects. Both pull hyper 1.12.0 /
hyper-util 0.1.21 transitively (`Cargo.lock`).

## 1. HTTP server: axum on `tokio::net::UnixListener`

Choice: axum 0.8.9 — `UnixListener` is a first-class `Listener`, and `Connected<IncomingStream<UnixListener>>`
gives per-connection peer cred without a hand-written hyper accept loop.

- `$R/axum-0.8.9/src/serve/mod.rs:97` `pub fn serve<L, M, S>(listener: L, make_service: M) -> Serve<L, M, S> where L: Listener, M: for<'a> Service<IncomingStream<'a, L>, ...>`
- `$R/axum-0.8.9/src/serve/listener.rs:46` `impl Listener for tokio::net::UnixListener { type Io = tokio::net::UnixStream; type Addr = tokio::net::unix::SocketAddr; ...}`
- `$R/axum-0.8.9/src/serve/mod.rs:437` `pub fn io(&self) -> &L::Io` (on `IncomingStream`)
- `$R/axum-0.8.9/src/routing/mod.rs:537` `pub fn into_make_service_with_connect_info<C>(self) -> IntoMakeServiceWithConnectInfo<Self, C>`
- `$R/tokio-1.54.1/src/net/unix/stream.rs:981` `pub fn peer_cred(&self) -> io::Result<UCred>`; `$R/tokio-1.54.1/src/net/unix/ucred.rs:31` `pub fn pid(&self) -> Option<unix::pid_t>`, `:16` `pub fn uid(&self) -> unix::uid_t`
- Body limit: `$R/axum-core-0.5.6/src/extract/default_body_limit.rs:150` `pub const fn max(limit: usize) -> Self`; the
  rejection is `LengthLimitError` with `#[status = PAYLOAD_TOO_LARGE]` (`$R/axum-core-0.5.6/src/extract/rejection.rs:41-47`).
  Default limit without the layer is 2 MiB (`$R/axum-core-0.5.6/src/ext_traits/request.rs:319`).
- Streaming body: `$R/axum-core-0.5.6/src/body.rs:59` `pub fn from_stream<S>(stream: S) -> Self`.
- axum serves each connection with `hyper_util::server::conn::auto::Builder` (`$R/axum-0.8.9/src/serve/mod.rs:391`), no half-close option set.

```rust
#[derive(Clone, Debug)]
struct Peer { pid: Option<i32>, uid: u32 }
impl Connected<IncomingStream<'_, UnixListener>> for Peer {
    fn connect_info(s: IncomingStream<'_, UnixListener>) -> Self {
        let c = s.io().peer_cred().ok();
        Peer { pid: c.and_then(|c| c.pid()), uid: c.map(|c| c.uid()).unwrap_or(u32::MAX) }
    }
}
let app = Router::new()
    .route("/send", post(|ConnectInfo(p): ConnectInfo<Peer>, Json(v): Json<serde_json::Value>| async move { ... }))
    .route("/stream", get(|| async { Body::from_stream(line_stream) }))
    .layer(DefaultBodyLimit::max(1 << 20));
axum::serve(UnixListener::bind(&sock)?, app.into_make_service_with_connect_info::<Peer>()).await?;
```

Live: `whoami: 200 OK Some(2627845) 1000 (self pid 2627845)`; `send small: 200 OK`; body of 1 MiB+10 →
`send big: 413 Payload Too Large`; stream chunks arrived at 101/202/303 ms (each `Ok(String)` item of the stream
is flushed as its own chunk).

Client gone during a long GET: hyper's h1 dispatcher keeps reading while a request is in flight and, on EOF,
closes the connection with an error (`$R/hyper-1.12.0/src/proto/h1/conn.rs:493` `fn mid_message_detect_eof`,
`num_read == 0` → `Error::new_incomplete()`; skipped only if `allow_half_close`). The connection future ends and
the handler future is dropped. Detection = a drop guard in the handler (or the `Body` stream being dropped).
Live: raw client sent `GET /wait`, closed after 200 ms → `abandon: Some("handler future dropped") after 30.07µs`.

```rust
.route("/wait", get(move || { let guard = DropFlag(tx.clone()); async move {
    tokio::select! { ev = next_event() => ..., _ = tokio::time::sleep(Duration::from_secs(25)) => ... }
    drop(guard); /* Drop impl of DropFlag fires also when hyper drops the future */ }}))
```

## 2. HTTP client on the unix socket

Choice: reqwest 0.13.5 `ClientBuilder::unix_socket` — the same crate as the FCM client, so no second HTTP stack.

- `$R/reqwest-0.13.5/src/async_impl/client.rs:1829` `pub fn unix_socket(mut self, path: impl UnixSocketProvider) -> ClientBuilder` ("all connections will use this Unix socket ... DNS resolution will not be done", same file, doc above).
- `$R/reqwest-0.13.5/src/async_impl/response.rs:310` `pub async fn chunk(&mut self) -> crate::Result<Option<Bytes>>` (no `stream` feature needed; `bytes_stream` at `:351` needs `stream`).

```rust
let c = reqwest::Client::builder().unix_socket(sock_path).build()?;
let r = c.post("http://linkd/send").json(&msg).send().await?;
let mut r = c.get("http://linkd/pair").send().await?;
while let Some(chunk) = r.chunk().await? { /* split lines */ }
```

Live: all requests above were made with this client. Note: a reqwest built with `rustls` links aws-lc-rs even
for a pure-unix CLI (vendored C build of aws-lc-sys 0.47.0); if CLI binary size matters, a separate thin client on
hyper is possible but was not checked.

## 3. pidfd and ppid

Choice: rustix 1.1.6 `pidfd_open` + tokio `AsyncFd` (readable = exited) — safe `OwnedFd`, no raw `libc::syscall`.

- `$R/rustix-1.1.6/src/process/pidfd.rs:29` `pub fn pidfd_open(pid: Pid, flags: PidfdFlags) -> io::Result<OwnedFd>`; `PidfdFlags::NONBLOCK` (`:14`)
- `$R/rustix-1.1.6/src/pid.rs:43` `pub const fn from_raw(raw: RawPid) -> Option<Self>`
- `$R/tokio-1.54.1/src/io/async_fd.rs:267` `pub unsafe fn register_with_interest(...)`; `:239` `pub unsafe fn register(inner: T) -> Result<Self, AsyncFdRegisterError<T>>`.
  `AsyncFd::new` is now `#[deprecated(note = "unsound due to lack of I/O safety; use AsyncFd::register instead")]` (`:908-911`), `try_new` at `:935`.
- `$R/tokio-1.54.1/src/io/async_fd.rs:688` `pub async fn readable<'a>(&'a self) -> io::Result<AsyncFdReadyGuard<'a, T>>`

```rust
async fn wait_pid_exit(pid: i32) -> io::Result<()> {
    let pid = rustix::process::Pid::from_raw(pid).ok_or(io::ErrorKind::InvalidInput)?;
    let fd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::NONBLOCK)?;
    // SAFETY: OwnedFd is moved in and stays open for the AsyncFd's lifetime.
    let afd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }.map_err(|e| e.into_parts().1)?;
    afd.readable().await?;   // EPOLLIN = process exited (zombie or reaped)
    Ok(())
}
```

Live: `sleep 0.3` child → `pidfd: exit seen after 300.601098ms`.

Kernel: `pidfd_open` since Linux 5.3, `PIDFD_NONBLOCK` since 5.10; the fd is readable (EPOLLIN) when the task
terminates and becomes a zombie, EPOLLHUP when reaped (man7 pidfd_open(2), man-pages 6.19). Minimum for this code:
Linux 5.10 (we have 7.3).

PID reuse: once the pidfd is open it refers to that process forever; the race is only between getting the
number (SO_PEERCRED) and `pidfd_open`. Mitigation: open the pidfd right at accept in `connect_info` (store
`Arc<OwnedFd>` in `Peer`) and drop the request if `pidfd_send_signal(fd, 0)`/readability says it already exited.
Race-free variant `SO_PEERPIDFD` (pidfd of the socket peer): value 77 on x86_64
(`$R/linux-raw-sys-0.12.1/src/x86_64/net.rs:1241`); rustix 1.1.6 has no wrapper (only `socket_peercred`,
`$R/rustix-1.1.6/src/net/sockopt.rs:1692`); not confirmed that `libc::SO_PEERPIDFD` is public in libc 0.2.191
(defined in `src/new/linux_uapi/asm/socket.rs:169`, re-exported `pub(crate)` at `src/new/mod.rs:95`). Kernel
version for SO_PEERPIDFD (6.5) not confirmed from a primary source.

ppid: read `/proc/<pid>/stat` by hand, split after the last `)` (comm may contain spaces/parentheses), field 4:

```rust
let s = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
let rest = &s[s.rfind(')').ok_or(InvalidData)? + 2..];   // "S <ppid> ..."
let ppid: i32 = rest.split(' ').nth(1).and_then(|v| v.parse().ok()).ok_or(InvalidData)?;
```

Live: `ppid of self: 2627824 (std parent 2627824)` (matches `std::os::unix::process::parent_id`). No crate needed.

## 4. zbus

Choice: zbus 6.3.0 (released 2026-11-13, `$R/zbus-6.3.0/CHANGELOG.md:8`) with `default-features = false,
features = ["tokio", "proxy", "service"]` — runs on the caller's tokio runtime, no own executor thread.

- Features: `tokio = ["comms", "dep:tokio"]`, `proxy`, `service`; default is `default-rt, proxy, service, object-manager, tracing` (`$R/zbus-6.3.0/Cargo.toml`, `[features]`).
- `$R/zbus-6.3.0/src/runtime/tokio_rt.rs:1-2` "The Tokio backend: Tokio's reactor for readiness, its timer, its tasks, its connects ..."; socket watched through `AsyncFd` (`:18`).
- `$R/zbus-6.3.0/src/connection/builder.rs:134` `pub fn session() -> Self`; `:229` `pub fn address<A>(address: A) -> Self`; `:534` `pub fn name<W>(mut self, well_known_name: W) -> Self`; `:486` `pub fn serve_at<P, I>(self, path: P, iface: I) -> Self`; `:654` `pub async fn build(self) -> Result<Connection>`. Builder methods return `Self`, errors surface at `build()`.
- `$R/zbus-6.3.0/src/connection/mod.rs:1506` `pub async fn session() -> Result<Self>`; `:614` `pub async fn emit_signal<...>(&self, destination: Option<D>, path: P, interface: I, signal_name: M, body: &B) -> Result<()>`
- Proxy macro: "for each signal method declared, this macro will provide a method, named `receive_<method_name>`" (`$R/zbus_macros-6.3.0/src/lib.rs:108`).

```rust
#[zbus::proxy(interface = "org.freedesktop.ScreenSaver",
    default_service = "org.freedesktop.ScreenSaver", default_path = "/org/freedesktop/ScreenSaver")]
trait ScreenSaver {
    fn get_active(&self) -> zbus::Result<bool>;
    #[zbus(signal)] fn active_changed(&self, active: bool) -> zbus::Result<()>;
}
let conn = match zbus::Connection::session().await { Ok(c) => c, Err(e) => { warn!(..); return } };
let p = ScreenSaverProxy::new(&conn).await?;
let locked = p.get_active().await?;
let mut s = p.receive_active_changed().await?;
while let Some(m) = s.next().await { let active = m.args()?.active; }   // futures_util::StreamExt
```

Live: `GetActive: false`, `ActiveChanged: true` (from the fake service, see 10); unreachable address →
`Err(Connection(Os { code: 2, kind: NotFound ...}))` after 52 µs (no hang, no panic).
Idle cost: with this connection + signal stream open, the whole process had 0 context switches in 10 s (see 8).

## 5. FCM: HTTPS client and JWT RS256

HTTPS: reqwest 0.13.5 `default-features = false, features = ["json", "rustls"]` — `rustls = [__rustls-aws-lc-rs,
dep:rustls-platform-verifier, __rustls]` (`cargo info reqwest`): rustls with aws-lc-rs, OS trust store via
rustls-platform-verifier, no OpenSSL. In 0.13 `default-tls = [rustls]`; `rustls-no-provider` exists for a
different provider.
- Provider pick: `CryptoProvider::get_default()` if one is installed, else `default_rustls_crypto_provider()` →
  `rustls::crypto::aws_lc_rs::default_provider()` (`$R/reqwest-0.13.5/src/async_impl/client.rs:721-723`, `:2499-2511`).
  So the phone TLS server should install/use aws-lc-rs too (rustls 0.23.46 default feature `aws_lc_rs`,
  `cargo tree -e features -i rustls` → `rustls feature "aws_lc_rs"`), or both call
  `rustls::crypto::aws_lc_rs::default_provider().install_default()` at startup.
- `cargo tree -i openssl-sys` → "did not match any packages"; `cargo tree -i ring` → "nothing to print";
  `cargo tree -i aws-lc-rs --depth 1` → used by jsonwebtoken, rustls, rustls-webpki.
- http2 is off with these features (`http2` is a separate feature); FCM v1 HTTP/1.1 POST works without it (not tested against Google).

JWT: jsonwebtoken 12.0.0 with `use_pem, aws_lc_rs` — the same aws-lc-rs as rustls, PKCS#8 PEM accepted.
- `$R/jsonwebtoken-12.0.0/src/encoding.rs:69` `pub fn from_rsa_pem(key: &[u8]) -> Result<Self>` (PKCS#1 or PKCS#8, `src/pem/decoder.rs:34`); `:160` `pub fn encode<T: Serialize>(header: &Header, claims: &T, key: &EncodingKey) -> Result<String>`; `src/header.rs:234` `pub fn new(algorithm: Algorithm) -> Self`.
- Provider: chosen automatically if exactly one of `aws_lc_rs` / `rust_crypto` is enabled, else must `install_default()` (`src/crypto/mod.rs:98-128`); `CryptoProvider::try_get_default()` to fail early.

```rust
let key = jsonwebtoken::EncodingKey::from_rsa_pem(sa.private_key.as_bytes())?;   // "-----BEGIN PRIVATE KEY-----"
let claims = json!({"iss": sa.client_email, "scope": "https://www.googleapis.com/auth/firebase.messaging",
                    "aud": "https://oauth2.googleapis.com/token", "iat": now, "exp": now + 3600});
let jwt = jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)?;
// POST https://oauth2.googleapis.com/token form grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer&assertion=<jwt>
```
Live: key from `openssl genpkey -algorithm RSA` (PKCS#8, `-----BEGIN PRIVATE KEY-----`) → `jwt: len 616 verify true`
(verified with `DecodingKey::from_rsa_pem` + `Validation::new(RS256)`). The token POST is form-encoded: reqwest
`form` feature or a hand-built `application/x-www-form-urlencoded` body (the JWT and grant type need no escaping
beyond `:` → `%3A`; which one to use is a plan decision). The real exchange with Google was not tested.

## 6. reflink and flock

reflink: reflink-copy 0.1.32 — `$R/reflink-copy-0.1.32/src/lib.rs:232` `pub fn reflink_or_copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<Option<u64>>` (`Ok(None)` = reflinked, `Ok(Some(n))` = copied n bytes, doc `:215-220`).
Live on tmpfs: `reflink_or_copy on /tmp: Some(2)` (fallback copy). Gotcha (live): an existing destination gives
`Err(AlreadyExists, "File exists")` — no fallback for it (`lib.rs:237-240` matches `NotFound | PermissionDenied | AlreadyExists`).
Copy to a fresh temp name in the target dir, then `rename`.

flock: std, stable since 1.89.0 (`library/std/src/fs.rs:864` `#[stable(feature = "file_lock", since = "1.89.0")] pub fn lock(&self) -> io::Result<()>`,
doc: "corresponds to the `flock` function on Unix with the `LOCK_EX` flag"; `:917` `lock_shared`, `:981` `pub fn try_lock(&self) -> Result<(), TryLockError>`; std path `~/.local/share/rustup/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/src/rust/`). No crate.
Live: `f1.lock()` then a second fd's `try_lock` → `Err("lock acquisition failed because the operation would block")`.
Blocking `lock()` blocks the thread: call it in `spawn_blocking` or use `try_lock` + retry.

```rust
let f = OpenOptions::new().read(true).write(true).create(true).open(dir.join("devices.lock"))?;
f.lock()?;  /* read devices.json, write tmp, rename */  f.unlock()?;
```

## 7. QR in the terminal

qrcode 0.14.1 with `default-features = false` (default pulls `image, svg, pic`, `$R/qrcode-0.14.1/Cargo.toml` `[features]`); the unicode renderer needs no feature (built without defaults).
- `$R/qrcode-0.14.1/src/lib.rs:75` `pub fn new<D: AsRef<[u8]>>(data: D) -> QrResult<Self>`; `:249` `pub fn render<P: Pixel>(&self) -> Renderer<P>`; `src/render/unicode.rs:8` `pub enum Dense1x2` (two modules per character cell).

```rust
let img = qrcode::QrCode::new(url.as_bytes())?
    .render::<qrcode::render::unicode::Dense1x2>()
    .quiet_zone(true)
    .build();   // String; for dark-on-light inversion: .dark_color(Dense1x2::Light).light_color(Dense1x2::Dark)
println!("{img}");
```
Live: 19-byte payload → 17 text lines (output in `/tmp/rlaude-rt-facts.Dg5f8N` probe run). Readability by a phone camera was not tested.

## 8. tokio runtime

Choice: `new_current_thread()` — one thread, fewer RSS, and the same zero idle wakeups as multi_thread.

Live, idle state = axum server listening, one pending 25 s long-poll on an open connection, zbus connection with
`ActiveChanged` stream, pidfd watch on a running `sleep 1000`, measured over 10 s via `/proc/<pid>/task/*/status`
(`voluntary_ctxt_switches + nonvoluntary_ctxt_switches`):

| runtime | ctx switches / 10 s | threads | VmRSS |
|---|---|---|---|
| `Builder::new_current_thread().enable_all()` | 0 | 1 | 10892 kB |
| `Builder::new_multi_thread().worker_threads(2).enable_all()` | 0 | 3 | 12344 kB |

So tokio's timer has no periodic tick in idle (a pending `sleep(25s)` does not wake the process early), and zbus
on tokio adds no thread. Blocking work (`spawn_blocking`, `tokio::fs`) starts blocking-pool threads lazily; they
exit after idle timeout (not measured here). Features: `rt, net, time, macros, io-util, signal, sync`
(`signal` for SIGTERM from systemd; `fs` only if `tokio::fs` is used). Measurement is with release build and
debug-free probe, not the real daemon; 10 sessions/2 clients not simulated.

## 9. Versions only

serde 1.0.229 (`derive`), serde_json 1.0.154, toml 1.2.1 (`1.2.1+spec-1.1.0`), base64 0.23.1, clap 4.6.7
(`derive`) — all from `Cargo.lock` of the probe. clap: needed if `linkd` has subcommands (`pair`, `run`) and
`rlaude send` has flags; clap vs hand-parsing `std::env::args` is a plan decision (clap not exercised here).

## 10. Private D-Bus for tests

`which dbus-daemon dbus-broker dbus-broker-launch` → `/usr/bin/dbus-daemon /usr/bin/dbus-broker /usr/bin/dbus-broker-launch`.
Command used (works, no root, no contact with the user session bus):

```sh
dbus-daemon --session --nofork --print-address=1 --address=unix:path=$TMPDIR/bus > $TMPDIR/busaddr &
# first line of busaddr: unix:path=/tmp/.../bus,guid=...   -> pass to the test, kill the daemon after
```
In tests do not call `Connection::session()` (it would fall back to the real session bus); use
`zbus::connection::Builder::address(addr)` explicitly, or set `DBUS_SESSION_BUS_ADDRESS` for the child process.

Fake service on zbus (live: `GetActive: false`, signal received `ActiveChanged: true`):

```rust
struct FakeSaver { active: bool }
#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl FakeSaver {
    fn get_active(&self) -> bool { self.active }                       // exported as GetActive
    #[zbus(signal)] async fn active_changed(e: &SignalEmitter<'_>, active: bool) -> zbus::Result<()>;
}
let svc = zbus::connection::Builder::address(addr)
    .name("org.freedesktop.ScreenSaver").serve_at("/org/freedesktop/ScreenSaver", FakeSaver { active: false })
    .build().await?;
svc.emit_signal(None::<&str>, "/org/freedesktop/ScreenSaver", "org.freedesktop.ScreenSaver", "ActiveChanged", &(true,)).await?;
```
`dbus-broker` needs `dbus-broker-launch` with a config and a controller fd; not tried, dbus-daemon suffices.

## Not confirmed

- `SO_PEERPIDFD`: kernel version (6.5 per search snippet only) and whether `libc::SO_PEERPIDFD` is public.
- Real FCM / OAuth exchange with Google (no external requests made); HTTP/1.1-only reqwest against FCM.
- Which object path real desktops use for `org.freedesktop.ScreenSaver` (`/org/freedesktop/ScreenSaver` vs `/ScreenSaver`) — not checked.
- Idle numbers at 10 sessions / 2 clients; blocking-pool thread lifetime.

## Sources (web)

- https://man7.org/linux/man-pages/man2/pidfd_open.2.html → pidfd_open since 5.3, PIDFD_NONBLOCK since 5.10, EPOLLIN on zombie, EPOLLHUP on reap (man-pages 6.19, 2026-02-08) → kernel minimum in 3.
- https://man7.org/linux/man-pages/man7/unix.7.html → SO_PEERCRED returns creds "in effect at the time of the call to connect(2)"; page has no SO_PEERPIDFD → PID-race note in 3.
- https://lkml.iu.edu/2304.1/05416.html → SO_PEERPIDFD is the pidfd analog of SO_PEERCRED, motivated by PID recycling (2023-04-13) → race-free variant in 3; kernel version not stated there.
