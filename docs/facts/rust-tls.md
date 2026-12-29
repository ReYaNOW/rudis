# Rust TLS facts for linkd (rustls 0.23, tokio-rustls 0.26)

Checked 2026-11-14 against crate sources, not memory. Toolchain: `rustc 1.95.0 (59807616e 2026-04-14)`, `cargo 1.95.0`.
Probe crate: `/tmp/rlaude-tls-facts.sn3TQU/probe` (`src/lib.rs`, logs `build1.log`, `build2.log`).
**Compiled: yes. `cargo test --lib` -> 7 passed** (`build2.log`).

`REG` below = `~/.local/share/cargo/registry/src/index.crates.io-1949cf8c6b5b557f` (on this machine `CARGO_HOME=~/.local/share/cargo`, not `~/.cargo`).

## 1. Versions and provider

| crate | version | note |
|---|---|---|
| rustls | 0.23.46 | latest stable; `cargo search` shows `0.24.0-dev.3` = pre-release, do not use |
| tokio-rustls | 0.26.6 | |
| rustls-pki-types | 1.16.0 | re-exported as `rustls::pki_types` (`REG/rustls-0.23.46/src/lib.rs:677`) |
| rcgen | 0.14.10 | default features = `crypto, pem, ring` |
| ring | 0.17.14 | provider |
| hmac / sha2 | 0.13.0 / 0.11.1 | both on digest 0.11.3 |
| chacha20poly1305 | 0.11.0 | aead 0.6.1, hybrid-array |
| rand / getrandom | 0.10.3 / 0.4.3 | |
| tokio | 1.54.1 | |

**Provider: `ring`.** Defaults of rustls and tokio-rustls pull aws-lc-rs (`REG/rustls-0.23.46/Cargo.toml` `[features] default = ["aws_lc_rs","logging","prefer-post-quantum","std","tls12"]`; tokio-rustls `default = ["logging","tls12","aws_lc_rs"]`), so both need `default-features = false`.
Arguments: ring source is 8.2M vs aws-lc-sys 68M (`du -sh`); aws-lc-sys is a C/C++ build with a CMake builder path that has had Android NDK breakages (aws-lc-rs#918, NDK r27 + CMake toolchain; macro PR #9160, CMake builder cannot find NDK), whereas ring needs only the NDK clang via `TARGET_CC`/`CC_aarch64_linux_android`. aws-lc-sys 0.47 does default to its `cc` builder and lists `aarch64-linux-android` as a pre-generated-bindings target (`REG/aws-lc-sys-0.47.0/builder/main.rs:905`, cc builder preferred at `:766-790`). Sources disagree on CMake: rustls docs say "aws-lc-rs has additional build-time dependencies like cmake", the aws-lc-rs requirements page says CMake "Never required" for non-FIPS; the vendor page is newer and is what I trust, the choice of ring stands on size and a smaller C build. We need nothing aws-lc-only (FIPS, post-quantum KX).
Verified: probe has no aws-lc in the graph (`cargo tree -i aws-lc-rs` -> "did not match any packages").

```toml
rustls = { version = "0.23.46", default-features = false, features = ["ring", "std", "logging"] }
tokio-rustls = { version = "0.26.6", default-features = false, features = ["ring", "logging"] }
rcgen = "0.14.10"            # default: ring + pem
rustls-pki-types = "1.16.0"
sha2 = "0.11.1"; hmac = "0.13.0"; chacha20poly1305 = "0.11.0"; getrandom = "0.4.3"; rand = "0.10.3"
```
Always pass the provider explicitly: `rustls::crypto::ring::default_provider()` (`REG/rustls-0.23.46/src/crypto/ring/mod.rs:32`) + `ServerConfig::builder_with_provider` / `ClientConfig::builder_with_provider` (`server/server_conn.rs:510`, `client/client_conn.rs:354`, both `fn builder_with_provider(provider: Arc<CryptoProvider>) -> ConfigBuilder<Self, WantsVersions>`).

## 2. Server: TLS 1.3 only + own ClientCertVerifier

Builder chain (`REG/rustls-0.23.46/src/`):
- `builder.rs:207` `pub fn with_protocol_versions(self, versions: &[&'static versions::SupportedProtocolVersion]) -> Result<ConfigBuilder<S, WantsVerifier>, Error>`; use `&[&rustls::version::TLS13]`.
- `server/builder.rs:16` `pub fn with_client_cert_verifier(self, client_cert_verifier: Arc<dyn ClientCertVerifier>) -> ConfigBuilder<ServerConfig, WantsServerCert>`
- `server/builder.rs:65` `pub fn with_single_cert(self, cert_chain: Vec<CertificateDer<'static>>, key_der: PrivateKeyDer<'static>) -> Result<ServerConfig, Error>`

Trait, path `rustls::server::danger::ClientCertVerifier` (`lib.rs:659`), definition `verify.rs:160-275`, doc comments stripped:
```rust
pub trait ClientCertVerifier: Debug + Send + Sync {
    fn offer_client_auth(&self) -> bool { true }                              // default
    fn client_auth_mandatory(&self) -> bool { self.offer_client_auth() }      // default (=> true)
    fn root_hint_subjects(&self) -> &[DistinguishedName];                     // required
    fn verify_client_cert(&self, end_entity: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>],
                          now: UnixTime) -> Result<ClientCertVerified, Error>;           // required, :219
    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>,
                          dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error>; // required, :241
    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>,
                          dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error>; // required, :257
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme>;               // required, :268
    fn requires_raw_public_keys(&self) -> bool { false }                      // default
}
```
- Mandatory client cert: `client_auth_mandatory()` returning `true` (default already does). Server enforces it: no cert -> alert `CertificateRequired`, `Error::NoCertificatesPresented` (`server/tls13.rs:1127-1144`). Override explicitly so intent is visible.
- One scheme: `supported_verify_schemes` returns `vec![SignatureScheme::ECDSA_NISTP256_SHA256]`; this list is sent in CertificateRequest `signature_algorithms` (`server/tls13.rs:758-765`).
- Standard signature check: `rustls::crypto::verify_tls13_signature` (re-export `crypto/mod.rs:14`, def `webpki/verify.rs:192`):
  `pub fn verify_tls13_signature(msg: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct, supported_schemes: &WebPkiSupportedAlgorithms) -> Result<HandshakeSignatureValid, Error>`.
  It rejects schemes not in `supported_schemes.mapping` (`convert_scheme`, `webpki/verify.rs:95`), so a P-256-only table enforces the single scheme on the signature itself, not just in the offer.
- Algorithm argument: `CryptoProvider::signature_verification_algorithms: WebPkiSupportedAlgorithms` (`crypto/mod.rs:210`). Struct has two pub `'static` fields `all` and `mapping` (`webpki/verify.rs:60-83`, `#[derive(Clone, Copy)]`), so a restricted copy is built without extra crates:
```rust
pub fn p256_only(p: &CryptoProvider) -> WebPkiSupportedAlgorithms {
    let mapping: &'static [_] = p.signature_verification_algorithms.mapping;
    let entry = mapping.iter().find(|(s, _)| *s == SignatureScheme::ECDSA_NISTP256_SHA256).expect("p256");
    WebPkiSupportedAlgorithms { all: entry.1, mapping: std::slice::from_ref(entry) }
}
```
- Order: `verify_client_cert` runs on the Certificate message, `verify_tls13_signature` afterwards on CertificateVerify with `&certs[0]` (`server/tls13.rs:1204`). So the pairing-window branch in `verify_client_cert` cannot skip the signature check.
- TLS 1.2 method: `Err(Error::General("TLS 1.2 is not supported".into()))`.

Probe (compiled, `src/lib.rs` `ClientVerifier`, `server_config`):
```rust
fn verify_client_cert(&self, ee: &CertificateDer<'_>, inter: &[CertificateDer<'_>], _: UnixTime) -> Result<ClientCertVerified, Error> {
    if !inter.is_empty() { return Err(Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)); }
    let h = spki_sha256(ee)?;
    if self.trust.is_allowed(&h) || self.trust.pairing_open.load(Ordering::SeqCst) { Ok(ClientCertVerified::assertion()) }
    else { Err(Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)) }
}
fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error> {
    verify_tls13_signature(m, c, d, &self.algs)
}
// server_config:
let mut cfg = ServerConfig::builder_with_provider(p)
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_client_cert_verifier(Arc::new(ClientVerifier { trust, algs }))
    .with_single_cert(vec![cert], key)?;
```
`trust` is `Arc<Trust { allowed: RwLock<HashSet<[u8;32]>>, pairing_open: AtomicBool }>` shared with the pairing/revocation code; the verifier reads it on every handshake, so list changes apply to the next handshake without rebuilding `ServerConfig`.
Test `known_unknown_pairing`: unknown key + window closed -> server `invalid peer certificate: ApplicationVerificationFailure`, client `received fatal alert: AccessDenied`; window open -> accepted, handler re-check gives `known=false`; after insert -> `known=true`.

**Gotcha (observed):** in TLS 1.3 the client's `connect().await` returns `Ok` before the server has judged the client certificate; the rejection reaches the client only as an alert on the first read (`build1.log`: server Err, client `Ok(Some(Full))`; fixed in probe by checking `read_to_end`). The console client must treat the first read error as the auth failure.

Limits (5 s, 8 pending), tokio-rustls `TlsAcceptor::from(Arc<ServerConfig>)` (`REG/tokio-rustls-0.26.6/src/server.rs:23`), `pub fn accept<IO>(&self, stream: IO) -> Accept<IO>` (`server.rs:37`):
```rust
let permit = sem.clone().try_acquire_owned().map_err(|_| "busy")?;   // Semaphore::new(8)
let tls = tokio::time::timeout(Duration::from_secs(5), acceptor.accept(tcp)).await.map_err(|_| "timeout")??;
drop(permit);
```

## 3. Resumption off

Server fields (`REG/rustls-0.23.46/src/server/server_conn.rs`): `pub session_storage: Arc<dyn StoresServerSessions>` (:323), `pub ticketer: Arc<dyn ProducesTickets>` (:329), `pub max_early_data_size: u32` (:366), `pub send_tls13_tickets: usize` (:399, doc: "If this is 0, no tickets are sent"), plus `max_tls13_tickets` (default 0).
Defaults (`server/builder.rs:113-123`): `session_storage: ServerSessionMemoryCache::new(256)` (with `std`), `ticketer: NeverProducesTickets` (crate-private), `send_tls13_tickets: 2`, `max_early_data_size: 0`.
So the default server **does** issue TLS 1.3 tickets: with a disabled ticketer it falls back to stateful IDs stored in `session_storage` (`server/tls13.rs:1344-1357`). Turn off both:
```rust
cfg.send_tls13_tickets = 0;                                            // no NewSessionTicket
cfg.session_storage = Arc::new(rustls::server::NoServerSessionStorage {}); // nothing to resume from
```
(`NoServerSessionStorage` exported at `lib.rs:643`.) Keep `ticketer` and `max_early_data_size` at defaults.
Client: `pub resumption: Resumption` (`client/client_conn.rs:191`), `Resumption::disabled()` (`:513`, store = `NoClientSessionStorage`, TLS 1.2 resumption disabled); `enable_early_data` default false (`:227`).
```rust
cfg.resumption = rustls::client::Resumption::disabled();
```

## 4. Client: pinned server SPKI + client cert

`rustls::client::danger::ServerCertVerifier` (`lib.rs:611`, def `verify.rs:69-158`):
```rust
pub trait ServerCertVerifier: Debug + Send + Sync {
    fn verify_server_cert(&self, end_entity: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>, ocsp_response: &[u8], now: UnixTime) -> Result<ServerCertVerified, Error>; // :83
    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error>; // :107
    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, Error>; // :128
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme>;                       // :139
    fn requires_raw_public_keys(&self) -> bool { false }                              // default
    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> { None }             // default, :153
}
```
Builder: `client/builder.rs:85` `pub fn dangerous(self) -> danger::DangerousClientConfigBuilder`; `:107` `pub fn with_custom_certificate_verifier(self, verifier: Arc<dyn verify::ServerCertVerifier>) -> ConfigBuilder<ClientConfig, WantsClientCert>`; `:146` `pub fn with_client_auth_cert(self, cert_chain: Vec<CertificateDer<'static>>, key_der: PrivateKeyDer<'static>) -> Result<ClientConfig, Error>`.
```rust
let mut cfg = ClientConfig::builder_with_provider(p)
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(ServerPin { pin: server_pin, algs }))
    .with_client_auth_cert(vec![cert], key)?;
cfg.resumption = rustls::client::Resumption::disabled();
// connect: TlsConnector::from(Arc::new(cfg)).connect(ServerName::try_from("linkd")?, tcp).await
```
`TlsConnector::connect<IO>(&self, domain: ServerName<'static>, stream: IO) -> Connect<IO>` (`REG/tokio-rustls-0.26.6/src/client.rs:45`). `ServerPin::verify_server_cert` = `intermediates.is_empty() && spki_sha256(end_entity)? == self.pin`; signature methods as on the server. Test: wrong pin -> client Err.

## 5. SPKI bytes and peer cert after handshake

- `rustls::server::ParsedCertificate` (`lib.rs:654`; `webpki/verify.rs:129-144`): `impl TryFrom<&CertificateDer<'_>>`, `pub fn subject_public_key_info(&self) -> SubjectPublicKeyInfoDer<'static>`. It delegates to webpki `EndEntityCert::subject_public_key_info`, doc: "This **does** include the outer `SEQUENCE` tag and length" (`REG/rustls-webpki-0.103.17/src/cert.rs:234-243`) = full DER SubjectPublicKeyInfo, the input of the usual SPKI-SHA256 pin (RFC 7469 style). No x509-parser needed.
- Same bytes as rcgen `PublicKeyData::subject_public_key_info(&self) -> Vec<u8>` (`REG/rcgen-0.14.10/src/key_pair.rs:762`): test `spki_matches_rcgen` passes; so the pin can be computed from the key file without a cert.
```rust
pub fn spki_sha256(cert: &CertificateDer<'_>) -> Result<[u8; 32], Error> {
    let parsed = ParsedCertificate::try_from(cert)?;
    Ok(Sha256::digest(parsed.subject_public_key_info().as_ref()).into())
}
```
- After handshake: tokio-rustls server `TlsStream::get_ref(&self) -> (&IO, &ServerConnection)` (`server.rs:377`), client `(&IO, &ClientConnection)` (`client.rs:249`); `CommonState::peer_certificates(&self) -> Option<&[CertificateDer<'static>]>` (`REG/rustls-0.23.46/src/common_state.rs:139`).
```rust
let (_, conn) = tls.get_ref();
let peer = &conn.peer_certificates().expect("client cert is mandatory")[0];
let known = trust.is_allowed(&spki_sha256(peer)?);   // false => paired-window newcomer
```

## 6. rcgen 0.14.10

`KeyPair::generate_for(alg: &'static SignatureAlgorithm) -> Result<Self, Error>` (`key_pair.rs:96`), `rcgen::PKCS_ECDSA_P256_SHA256` (`sign_algo.rs:159`), `CertificateParams::new(subject_alt_names: impl Into<Vec<String>>) -> Result<Self, Error>` (`certificate.rs:111`), `CertificateParams::self_signed(&self, signing_key: &impl SigningKey) -> Result<Certificate, Error>` (`:154`), `Certificate::der(&self) -> &CertificateDer<'static>` (`:35`), `pem()` (`:41`), `KeyPair::serialize_der(&self) -> Vec<u8>` PKCS#8 (`key_pair.rs:432`), `serialize_pem(&self) -> String` PKCS#8 PEM (`:444`), `KeyPair::from_pem(&str)` (`:195`), `impl From<KeyPair> for PrivateKeyDer<'static>` (`:612`).
Load back into rustls: pki-types trait `PemObject::from_pem_slice(pem: &[u8]) -> Result<Self, Error>` (`REG/rustls-pki-types-1.16.0/src/pem.rs:21`), also `from_pem_file`.
```rust
let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
let cert = CertificateParams::new(vec!["linkd".to_string()])?.self_signed(&kp)?;
let cert_der: CertificateDer<'static> = cert.der().clone();
let key_pem: String = kp.serialize_pem();                       // store on disk
use rustls::pki_types::pem::PemObject;
let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())?;
let key2: PrivateKeyDer<'static> = PrivatePkcs8KeyDer::from(kp.serialize_der()).into(); // DER path
```
No validity period is checked: our verifiers never look at `now`. rcgen default validity is irrelevant (inference: not inspected).

## 7. Negative tests

(a) Cert A, CertificateVerify by key B: **possible**. `CertifiedKey::from_der` checks `keys_match` and refuses (`crypto/signer.rs:159-171`; probe asserts `is_err()`), `with_client_auth_cert` uses `from_der` (`client/builder.rs:146-153`), but `CertifiedKey::new(cert: Vec<CertificateDer<'static>>, key: Arc<dyn SigningKey>) -> Self` (`signer.rs:180`) does not check, and `keys_match` is called nowhere else in rustls (`grep -rn keys_match`). Use a custom `ResolvesClientCert` (`client/client_conn.rs:98-133`):
`fn resolve(&self, root_hint_subjects: &[&[u8]], sigschemes: &[SignatureScheme]) -> Option<Arc<sign::CertifiedKey>>;` + required `fn has_certs(&self) -> bool;` (`:132`) + default `only_raw_public_keys`; install with `with_client_cert_resolver(self, Arc<dyn ResolvesClientCert>) -> ClientConfig` (`client/builder.rs:161`). Key B: `provider.key_provider.load_private_key(PrivateKeyDer) -> Result<Arc<dyn SigningKey>, Error>` (`crypto/mod.rs:346`).
```rust
let key_b = p.key_provider.load_private_key(key_of(&b))?;
let ck = Arc::new(CertifiedKey::new(vec![a.cert.clone()], key_b));
... .with_custom_certificate_verifier(pin).with_client_cert_resolver(Arc::new(Mismatch(ck)));
```
Observed: server `invalid peer certificate: BadSignature`, client `received fatal alert: DecryptError` (on read).

(b) TLS 1.2-only client: needs rustls feature `tls12` (otherwise `rustls::version::TLS12` is absent; `tls12 = []` in features). `ClientConfig::builder_with_provider(p).with_protocol_versions(&[&rustls::version::TLS12])`. Observed: server `peer is incompatible: Tls12NotOfferedOrEnabled`, client `received fatal alert: ProtocolVersion`; server's `verify_tls12_signature` is never reached. Inference (not verified): put `tls12` only on the test build (e.g. dev-dependency `rustls = { features = ["tls12"] }`); resolver v2 does not leak dev-dep features into the normal build.

(c) No resumption: `CommonState::handshake_kind(&self) -> Option<HandshakeKind>` (`common_state.rs:188`), `pub enum HandshakeKind { Full, FullWithHelloRetryRequest, Resumed }` (`:856`, exported `lib.rs:546`). Test: client with **default** resumption (memory cache) dials twice, reads to EOF each time (tickets arrive post-handshake); expect `(Some(Full), Some(Full))` -> passes (`no_resumption`). Control with server `send_tls13_tickets = 2` + `ServerSessionMemoryCache::new(16)` gives `(Some(Full), Some(Resumed))` -> passes (`control_resumption_detectable`), so the test does detect resumption.
```rust
let (_, c1) = tokio::join!(serve_one(..), dial(addr, cfg.clone()));
let (_, c2) = tokio::join!(serve_one(..), dial(addr, cfg));
assert_eq!((c1?, c2?), (Some(HandshakeKind::Full), Some(HandshakeKind::Full)));
```

## 8. HMAC, AEAD, RNG

- hmac 0.13.0 + sha2 0.11.1: `pub use digest::{self, KeyInit, Mac, ...}` (`REG/hmac-0.13.0/src/lib.rs:20`); `Mac::verify_slice(self, tag: &[u8]) -> Result<(), MacError>` uses `ct_eq` (`REG/digest-0.11.3/src/mac.rs:58,139-146`). `new_from_slice` is on `KeyInit` now.
  `let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(&key)?; m.update(msg); m.verify_slice(&tag)?;`
- chacha20poly1305 0.11.0: `pub type Nonce = Array<u8, U12>` (`src/lib.rs:176`), `Key = Array<u8, U32>` (`:171`); `Aead` is **not** re-exported at top level (`:149`), import `chacha20poly1305::aead::{Aead, Payload}`; `Aead::encrypt(&self, nonce: &Nonce<Self>, plaintext: impl Into<Payload>) -> Result<Vec<u8>>` (`REG/aead-0.6.1/src/lib.rs:131-143`), `Payload { msg, aad }` (`:421`).
  `let c = ChaCha20Poly1305::new(&Key::from(k32)); let ct = c.encrypt(&Nonce::from(n12), Payload { msg, aad })?; let pt = c.decrypt(&Nonce::from(n12), Payload { msg: &ct, aad })?;`
- getrandom 0.4.3: `pub fn fill(dest: &mut [u8]) -> Result<(), Error>` (`src/lib.rs:87`) -> `getrandom::fill(&mut key)?;`
- rand 0.10.3: `pub fn fill<T: Fill>(dest: &mut [T])` under feature `thread_rng` (default) (`src/lib.rs:314`) -> `rand::fill(&mut nonce);`. For keys prefer `getrandom::fill` (one dependency, error is visible).
Test `misc_crypto` passes (wrong AAD -> decrypt Err).

## Sources (web)
- https://docs.rs/rustls/0.23.46/rustls/index.html -> aws-lc-rs default, ring via feature, "aws-lc-rs has additional build-time dependencies like cmake" -> supports provider choice/feature setup.
- https://aws.github.io/aws-lc-rs/requirements/index.html -> non-FIPS: C compiler required, CMake/bindgen/Go never required -> limits the cmake argument.
- https://github.com/aws/aws-lc-rs/issues/918 -> aarch64 Android link failure (aws-lc-sys 0.32.2, NDK r27 CMake bug), fixed by NDK upgrade/env -> Android build fragility of aws-lc.
- https://github.com/macro-inc/macro/pull/9160 -> CMake builder fails to find NDK, fix `AWS_LC_SYS_CMAKE_BUILDER_<target>=0` -> same, independent project.
Coverage: queries "aws-lc-sys aarch64-linux-android build problem NDK", "ring crate aarch64-linux-android cross compile problem cargo-ndk"; refutation (ring worse on Android): not found (only old ring 0.16 issues in snippets, not read).
