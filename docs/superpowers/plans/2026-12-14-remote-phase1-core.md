# 원격 프로그램 1단계(핵심 연결·화면·입력) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 코드를 입력하면 다른 PC에 바로 접속해 화면을 보고(1080p60, 하드웨어 인코딩) 마우스·키보드로 조작할 수 있고, 한 번 접속한 PC는 목록에서 더블클릭으로 다시 접속되는 Windows 앱(`remote.exe`)을 만든다.

**Architecture:** Cargo 워크스페이스. 순수 로직(코드·메시지·조각화·페어링 암호)은 OS 의존 없는 크레이트로 분리해 단위 테스트한다. 서로 찾기는 공개 MQTT 브로커(교체 가능한 `Signal` 트레이트), 실제 연결은 세션마다 새 UDP 소켓에서 STUN → 홀펀칭 → QUIC(quinn, 인증서 지문 고정). 화면은 DXGI Desktop Duplication → Media Foundation H.264 하드웨어 인코더 → QUIC 데이터그램, 받는 쪽은 MF 디코더 → NV12 → egui/wgpu 셰이더로 그린다.

**Tech Stack:** Rust stable (MSVC 툴체인), tokio, quinn + rustls + rcgen, rumqttc, spake2, chacha20poly1305, hkdf/sha2, postcard + serde, `windows` 크레이트(DXGI/D3D11/Media Foundation/SendInput), eframe(egui, wgpu 백엔드), thiserror/anyhow.

**Spec:** `docs/superpowers/specs/2026-12-14-remote-desktop-design.md`

**이 계획의 범위:** 설계서 중 1단계. 이후 단계는 별도 계획:
- 2단계: 파일(끌어다 놓기·[파일 보내기]·파일 복사/붙여넣기), 텍스트 클립보드, 소리, 화질 자동 조절, 120fps 옵션
- 3단계: Windows 서비스 자동 실행, 잠금 화면·UAC 조작, 트레이, 설치 파일, 선택형 중계 서버

1단계 동안은 접속받는 쪽도 `remote.exe`를 직접 켜 둔 상태에서 동작하면 된다.

## Global Constraints

- Windows 10/11 64비트 전용. 툴체인 `stable-x86_64-pc-windows-msvc` (`rust-toolchain.toml`로 고정; 이 PC 기본값은 gnu이므로 반드시 지정).
- 계정·로그인 없음. 코드 입력 → 접속받는 PC에서 **첫 등록 때만 한 번 승인**(60초 안에 응답 없으면 거부) → 연결·등록. 등록된 기기의 이후 접속은 승인 없이 바로.
- 코드: 12자, 알파벳 `23456789ABCDEFGHJKLMNPQRSTUVWXYZ`(32자, 0/1/I/O 없음) ≈ 60비트, 표시 형식 `XXXX-XXXX-XXXX`. 사용자가 [새로 만들기]를 누르기 전까지 고정.
- 등록은 한 방향: A가 B의 코드로 접속하면 A만 B를 조작.
- 코드 인증 실패는 호스트에서 분당 5회로 제한.
- 모든 통신 종단 간 암호화. 신호 메시지 중 SPAKE2 첫 메시지 외에는 전부 봉인(AEAD).
- 기본 1080p(원격 해상도 그대로) 60fps, H.264. 화질 프리셋: 선명 30 Mbps / 자동 20 Mbps(2단계에서 자동 조절) / 빠름 8 Mbps.
- 지연 최우선: 오래된 프레임은 버린다. 버퍼링 금지.
- 게임 모드 단축키 `Ctrl+Alt+Shift+G`.
- UI 문구는 한국어.
- 데이터 위치: `%APPDATA%\Remote\` (`identity.json`, `trusted.json`, `peers.json`). 3단계에서 서비스용으로 옮길 수 있도록 경로는 `Store::open(dir)` 인자로 받는다.

## Review Focus

1. **코드를 대충 입력** (소문자, 공백, `O`/`0` 혼동, 대시 없음) → 정규화해서 받아들이고, 정말 틀린 코드면 10초 안에 "코드가 맞지 않습니다". Task 1, Task 2에 테스트.
2. **상대 PC가 꺼져 있음** → 무한 대기 없이 10초 안에 "컴퓨터가 꺼져 있거나 연결할 수 없습니다". Task 4에 테스트.
3. **접속 중 원격 해상도 변경·모니터 절전·UAC 화면 전환(DXGI ACCESS_LOST)** → 캡처를 다시 만들고 새 `VideoConfig`를 보내 뷰어가 새 크기로 이어서 그린다. Task 1(재조립기 크기 변경), Task 5(캡처 재생성)에 테스트.
4. **패킷 손실** → 화면이 영원히 멈추지 않고 키프레임을 요청해 회복. Task 1에 테스트.
5. **호스트에서 등록 기기를 삭제한 뒤 그 기기가 다시 접속 시도** → 거절되고 뷰어는 "이 컴퓨터에서 등록이 해제되었습니다. 코드로 다시 연결하세요". Task 2, Task 4에 테스트.

---

## File Structure

```
Cargo.toml                    워크스페이스
rust-toolchain.toml           msvc 고정
crates/proto/src/
  lib.rs
  code.rs                     DeviceCode 생성·정규화·토픽
  msg.rs                      Control 메시지, InputEvent, Signal 메시지
  frag.rs                     영상 프레임 조각화·재조립
crates/pairing/src/
  lib.rs
  identity.rs                 기기 ID, QUIC 인증서, 지문
  spake.rs                    SPAKE2 핸드셰이크 + 키 유도
  seal.rs                     AEAD 봉인/개봉
  store.rs                    identity/trusted/peers JSON 저장
  limit.rs                    실패 횟수 제한
crates/signal/src/
  lib.rs                      Signal 트레이트, MemorySignal
  mqtt.rs                     MqttSignal (브로커 여러 개 대체)
crates/link/src/
  lib.rs                      host_listen / viewer_connect_code / viewer_connect_saved
  stun.rs                     STUN 바인딩 요청
  punch.rs                    홀펀칭
  quic.rs                     quinn 엔드포인트, 지문 고정 검증기
crates/media/src/
  lib.rs
  capture.rs                  DXGI Desktop Duplication
  convert.rs                  BGRA → NV12 (ID3D11VideoProcessor)
  encode.rs                   MF H.264 인코더
  decode.rs                   MF H.264 디코더 → Nv12Frame
crates/input/src/
  lib.rs
  map.rs                      좌표 변환 (순수)
  inject.rs                   SendInput
  hook.rs                     저수준 키보드 훅 (뷰어 쪽)
crates/session/src/
  lib.rs
  host.rs                     호스트 세션 루프
  viewer.rs                   뷰어 세션
app/src/
  main.rs
  state.rs                    앱 상태, 백그라운드 런타임 연결
  ui/home.rs                  메인 화면
  ui/session.rs               접속 화면, 위쪽 바, 입력 수집
  render.rs                   NV12 → RGB wgpu 콜백
```

---

### Task 1: 워크스페이스와 프로토콜 (`proto`)

**Files:**
- Create: `Cargo.toml`, `rust-toolchain.toml`, `.gitignore`, `crates/proto/Cargo.toml`, `crates/proto/src/{lib,code,msg,frag}.rs`
- Test: 각 파일 안 `#[cfg(test)] mod tests`

**Interfaces:**
- Produces:
  - `pub struct DeviceCode(String)` — `DeviceCode::generate() -> DeviceCode`, `DeviceCode::parse(&str) -> Result<DeviceCode, CodeError>`, `fn display(&self) -> String` (`XXXX-XXXX-XXXX`), `fn as_str(&self) -> &str` (12자, 대시 없음), `fn topic(&self) -> String` = `"rmt/v1/c/" + hex(sha256("code:" + as_str()))[..32]`
  - `pub fn device_topic(device_id: &Uuid) -> String` = `"rmt/v1/d/" + hex(sha256("dev:" + id))[..32]`
  - `pub enum InputEvent { MouseAbs{x:u16,y:u16}, MouseRel{dx:i32,dy:i32}, MouseButton{button:MouseBtn,down:bool}, Wheel{dx:i16,dy:i16}, Key{scancode:u16,extended:bool,down:bool} }` — `MouseAbs`는 0..=65535로 정규화된 원격 화면 좌표; `MouseBtn { Left, Right, Middle, X1, X2 }`
  - `pub enum Control { Hello{device_id:Uuid,name:String}, VideoConfig{width:u32,height:u32}, Input(InputEvent), RequestKeyframe, SetBitrate{kbps:u32}, Ping{t_us:u64}, Pong{t_us:u64}, Bye{reason:ByeReason} }`, `ByeReason { User, NotTrusted, Error }`
  - `pub fn encode<T: Serialize>(&T) -> Vec<u8>` / `pub fn decode<T: DeserializeOwned>(&[u8]) -> Result<T, ProtoError>` (postcard)
  - `pub const MAX_FRAG_PAYLOAD: usize = 1100;`
  - `pub fn fragment(frame_id: u32, keyframe: bool, data: &[u8]) -> Vec<Vec<u8>>` — 각 조각 = 헤더 `frame_id:u32 LE, idx:u16, count:u16, flags:u8(bit0=keyframe)` + payload
  - `pub struct Reassembler` — `new() -> Self`, `push(&mut self, datagram: &[u8]) -> Option<CompleteFrame>`, `needs_keyframe(&self) -> bool`, `reset(&mut self)`; `CompleteFrame { frame_id:u32, keyframe:bool, data:Vec<u8> }`

규칙: 재조립기는 지금까지 완성된 가장 최신 `frame_id`보다 오래된 조각은 버린다. 미완성 프레임은 최대 4개만 들고 있다. 더 새 프레임이 완성되었는데 그 사이 프레임이 빠졌으면 `needs_keyframe = true`; 키프레임이 완성되면 false로 돌아간다. `needs_keyframe`가 true인 동안은 비키프레임을 돌려주지 않는다(깨진 화면 대신 마지막 정상 화면 유지).

- [ ] **Step 1:** `git init`, 워크스페이스 `Cargo.toml`(members = `crates/*`, `app`; resolver 2), `rust-toolchain.toml`(`[toolchain] channel = "stable-x86_64-pc-windows-msvc"`), `.gitignore`(`target/`). `cargo --version -v`가 msvc 호스트로 나오는지 확인.
- [ ] **Step 2: 실패하는 테스트 작성** — `code.rs`

```rust
#[test] fn generate_is_12_chars_from_alphabet() {
    let c = DeviceCode::generate();
    assert_eq!(c.as_str().len(), 12);
    assert!(c.as_str().chars().all(|ch| ALPHABET.contains(ch)));
}
#[test] fn display_has_dashes() { let c = DeviceCode::parse("K7M29QXP4HTD").unwrap(); assert_eq!(c.display(), "K7M2-9QXP-4HTD"); }
#[test] fn parse_normalizes_sloppy_input() {
    let want = DeviceCode::parse("K7M2-9QXP-4HTD").unwrap();
    for s in ["k7m2 9qxp 4htd", " K7M2-9QXP-4HTD ", "k7m29qxp4htd"] { assert_eq!(DeviceCode::parse(s).unwrap(), want); }
}
#[test] fn parse_rejects_lookalikes() {
    assert_eq!(DeviceCode::parse("K7M2-9QXP-4HTO").unwrap_err(), CodeError::InvalidChar('O'));
    assert_eq!(DeviceCode::parse("K7M2-9QXP-4HT1").unwrap_err(), CodeError::InvalidChar('1'));
}
#[test] fn parse_rejects_wrong_length() { assert_eq!(DeviceCode::parse("K7M2-9QXP").unwrap_err(), CodeError::WrongLength(8)); }
#[test] fn topic_is_stable() { let c = DeviceCode::parse("K7M29QXP4HTD").unwrap(); assert_eq!(c.topic(), c.clone().topic()); assert!(c.topic().starts_with("rmt/v1/c/")); assert_eq!(c.topic().len(), 9 + 32); }
```

정규화 규칙(이 계획이 정함): 대문자로 바꾸고, 공백·`-`·`_` 제거. `O`, `0`, `I`, `1`은 알파벳에 없으므로 `InvalidChar`로 거절 — 알파벳에서 애초에 뺐으니 생성된 코드에는 나오지 않고, 잘못 읽은 경우 UI가 "0/O, 1/I는 코드에 쓰이지 않습니다"를 보여 준다.

- [ ] **Step 3:** `cargo test -p proto` → 컴파일 실패 확인.
- [ ] **Step 4:** `code.rs` 구현 (`rand::rngs::OsRng`로 생성).
- [ ] **Step 5: 실패하는 테스트** — `msg.rs`: `Control`과 `InputEvent` 모든 변형이 `decode(&encode(&x)) == x`, 그리고 `decode::<Control>(&[0xff; 3])`가 `Err`.
- [ ] **Step 6: 실패하는 테스트** — `frag.rs`

```rust
#[test] fn roundtrip_large_frame() {
    let data: Vec<u8> = (0..50_000u32).map(|i| i as u8).collect();
    let mut r = Reassembler::new();
    let mut out = None;
    for d in fragment(7, true, &data) { assert!(d.len() <= MAX_FRAG_PAYLOAD + 9); out = r.push(&d).or(out); }
    let f = out.unwrap(); assert_eq!(f.frame_id, 7); assert!(f.keyframe); assert_eq!(f.data, data);
}
#[test] fn out_of_order_fragments_ok() { /* 조각 순서를 뒤집어 넣어도 완성 */ }
#[test] fn drops_stale_frames() { /* 8 완성 후 7의 조각들 → None */ }
#[test] fn loss_requires_keyframe_then_recovers() {
    let mut r = Reassembler::new();
    feed(&mut r, fragment(1, true, &[1; 3000]));      // 완성
    let mut f2 = fragment(2, false, &[2; 3000]); f2.pop(); feed(&mut r, f2); // 2 미완성
    assert!(feed(&mut r, fragment(3, false, &[3; 3000])).is_none()); // 3 완성되지만 2가 빠져서 버림
    assert!(r.needs_keyframe());
    assert!(feed(&mut r, fragment(4, true, &[4; 3000])).is_some());
    assert!(!r.needs_keyframe());
}
#[test] fn reset_after_size_change() { /* reset() 후 frame_id 1부터 다시 받아도 완성 */ }
#[test] fn garbage_datagram_ignored() { let mut r = Reassembler::new(); assert!(r.push(&[1,2]).is_none()); }
```

- [ ] **Step 7:** `msg.rs`, `frag.rs` 구현.
- [ ] **Step 8:** `cargo test -p proto` → 전부 PASS.
- [ ] **Step 9: Commit** `git add -A && git commit -m "proto: device code, control messages, frame fragmentation"`

---

### Task 2: 페어링과 저장소 (`pairing`)

**Files:**
- Create: `crates/pairing/Cargo.toml`, `crates/pairing/src/{lib,identity,spake,seal,store,limit}.rs`

**Interfaces:**
- Consumes: `proto::DeviceCode`
- Produces:
  - `pub struct Identity { pub device_id: Uuid, pub name: String, pub code: DeviceCode, pub cert_der: Vec<u8>, pub key_der: Vec<u8> }` — `Identity::create(name: &str) -> Identity` (rcgen 자기서명 ECDSA P-256), `fn fingerprint(&self) -> [u8; 32]` = sha256(cert_der), `fn regenerate_code(&mut self)`
  - `pub fn fingerprint_of(cert_der: &[u8]) -> [u8; 32]`
  - `pub struct Spake { .. }` — `Spake::start(code: &DeviceCode) -> (Spake, Vec<u8> /*outbound msg*/)`, `fn finish(self, inbound: &[u8]) -> Result<SessionKeys, PairError>`
  - `pub struct SessionKeys { pub seal_key: [u8;32], pub pair_secret: [u8;32] }` — HKDF-SHA256(ikm = SPAKE 공유키, salt = `"rmt-v1"`), info `"seal"` / `"pair"`
  - `pub fn key_from_pair_secret(pair_secret: &[u8;32], session: u64) -> [u8;32]` — HKDF info = `"saved"` ‖ session LE
  - `pub fn seal(key: &[u8;32], plaintext: &[u8]) -> Vec<u8>` (nonce 12바이트 랜덤을 앞에 붙임), `pub fn open(key: &[u8;32], sealed: &[u8]) -> Result<Vec<u8>, PairError>`
  - `pub enum PairError { WrongCode, Corrupt, RateLimited, Io(..) }` — `open` 실패는 `WrongCode`로 매핑해 상위로 올린다(첫 연결에서 개봉 실패 = 코드 틀림)
  - `pub struct TrustedDevice { device_id: Uuid, name: String, fingerprint: [u8;32], pair_secret: [u8;32] }` (호스트 쪽: 나를 조작해도 되는 기기)
  - `pub struct Peer { device_id: Uuid, name: String, fingerprint: [u8;32], pair_secret: [u8;32] }` (뷰어 쪽: 내가 조작하는 기기; 별명 변경 가능)
  - `pub struct Store` — `open(dir: &Path) -> Result<Store>`, `identity(&self) -> &Identity` (없으면 생성, 이름 = 컴퓨터 이름), `save_identity`, `trusted(&self) -> &[TrustedDevice]`, `add_trusted`, `remove_trusted(id)`, `find_trusted(id) -> Option<&TrustedDevice>`, `peers()`, `upsert_peer`, `rename_peer(id, name)`, `remove_peer(id)`. 저장은 임시 파일에 쓰고 rename(쓰다 꺼져도 파일이 깨지지 않게).
  - `pub struct RateLimiter` — `new(max: u32, per: Duration)`, `fn check(&mut self, now: Instant) -> Result<(), PairError>` (실패 기록 전에 확인), `fn record_failure(&mut self, now: Instant)`

키는 바이트 배열이므로 JSON에는 hex 문자열로 저장한다.

- [ ] **Step 1: 실패하는 테스트**

```rust
#[test] fn same_code_gives_same_keys() {
    let c = DeviceCode::parse("K7M29QXP4HTD").unwrap();
    let (a, ma) = Spake::start(&c); let (b, mb) = Spake::start(&c);
    let ka = a.finish(&mb).unwrap(); let kb = b.finish(&ma).unwrap();
    assert_eq!(ka.seal_key, kb.seal_key); assert_eq!(ka.pair_secret, kb.pair_secret);
}
#[test] fn wrong_code_cannot_open() {
    let (a, ma) = Spake::start(&DeviceCode::parse("K7M29QXP4HTD").unwrap());
    let (b, mb) = Spake::start(&DeviceCode::parse("K7M29QXP4HTE").unwrap());
    let ka = a.finish(&mb).unwrap(); let kb = b.finish(&ma).unwrap();
    assert_eq!(open(&kb.seal_key, &seal(&ka.seal_key, b"hi")).unwrap_err(), PairError::WrongCode);
}
#[test] fn seal_roundtrip_and_tamper() { /* 정상 개봉 OK, 한 바이트 바꾸면 Err */ }
#[test] fn saved_key_differs_per_session() { assert_ne!(key_from_pair_secret(&[1;32], 1), key_from_pair_secret(&[1;32], 2)); }
#[test] fn rate_limiter_blocks_sixth_failure_in_a_minute() {
    let mut l = RateLimiter::new(5, Duration::from_secs(60)); let t = Instant::now();
    for _ in 0..5 { l.check(t).unwrap(); l.record_failure(t); }
    assert_eq!(l.check(t).unwrap_err(), PairError::RateLimited);
    assert!(l.check(t + Duration::from_secs(61)).is_ok());
}
#[test] fn store_persists_and_removes_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let id = { let mut s = Store::open(dir.path()).unwrap(); let d = sample_trusted(); s.add_trusted(d.clone()).unwrap(); d.device_id };
    let mut s = Store::open(dir.path()).unwrap();
    assert!(s.find_trusted(&id).is_some());
    s.remove_trusted(&id).unwrap();
    assert!(Store::open(dir.path()).unwrap().find_trusted(&id).is_none());
}
#[test] fn identity_is_stable_across_opens() { /* device_id, code, fingerprint 동일 */ }
#[test] fn regenerate_code_keeps_trusted() { /* 코드 바뀜, trusted 그대로 */ }
```

- [ ] **Step 2:** `cargo test -p pairing` → 실패 확인.
- [ ] **Step 3:** 구현 (`spake2::Spake2::<Ed25519Group>::start_symmetric(&Password::new(code.as_str()), &Identity::new(b"rmt-v1"))`).
- [ ] **Step 4:** `cargo test -p pairing` → PASS.
- [ ] **Step 5: Commit** `git commit -m "pairing: identity, SPAKE2 keys, seal, store, rate limit"`

---

### Task 3: 서로 찾기 (`signal`)

**Files:**
- Create: `crates/signal/Cargo.toml`, `crates/signal/src/{lib,mqtt}.rs`

**Interfaces:**
- Produces:
  - `#[async_trait] pub trait Signal: Send + Sync { async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), SignalError>; async fn subscribe(&self, topic: &str) -> Result<mpsc::Receiver<Vec<u8>>, SignalError>; }`
  - `pub struct MemorySignal` — 테스트용, `MemorySignal::new() -> Arc<MemorySignal>`; 같은 인스턴스를 공유하는 모든 쪽에 전달. 구독 전 발행된 메시지는 버린다(MQTT 비보존 동작과 같게).
  - `pub struct MqttSignal` — `MqttSignal::connect(brokers: &[BrokerAddr]) -> Result<Arc<MqttSignal>, SignalError>`: 목록 순서대로 시도, 3초 안에 CONNACK 없으면 다음. 끊기면 같은 순서로 자동 재연결하고 구독 복구. QoS 1, retain 없음. 클라이언트 ID 랜덤.
  - `pub enum BrokerAddr { Tcp{host:String,port:u16}, Wss{url:String} }`
  - `pub fn default_brokers() -> Vec<BrokerAddr>` = `Tcp broker.emqx.io:1883`, `Tcp broker.hivemq.com:1883`, `Wss wss://broker.emqx.io:8084/mqtt`, `Wss wss://broker.hivemq.com:8884/mqtt`, `Tcp test.mosquitto.org:1883`

- [ ] **Step 1: 실패하는 테스트** — `memory_pubsub_delivers`(구독 후 발행 → 수신), `memory_ignores_before_subscribe`, `memory_topics_isolated`.
- [ ] **Step 2:** 실행 → 실패. **Step 3:** `MemorySignal` 구현. **Step 4:** PASS.
- [ ] **Step 5:** `MqttSignal` 구현 (rumqttc, `websocket` 기능 켜기). 테스트 `#[ignore] mqtt_live_roundtrip`: 두 개의 `MqttSignal`로 랜덤 토픽 왕복, 10초 제한.
- [ ] **Step 6:** `cargo test -p signal -- --include-ignored` (인터넷 필요) → PASS.
- [ ] **Step 7: Commit** `git commit -m "signal: Signal trait, in-memory and MQTT implementations"`

---

### Task 4: 연결 맺기 (`link`)

**Files:**
- Create: `crates/link/Cargo.toml`, `crates/link/src/{lib,stun,punch,quic}.rs`, `crates/link/tests/loopback.rs`

**Interfaces:**
- Consumes: `proto::{DeviceCode, device_topic, encode, decode}`, `pairing::{Store, Spake, SessionKeys, seal, open, key_from_pair_secret, RateLimiter, TrustedDevice, Peer, fingerprint_of}`, `signal::Signal`
- Produces:
  - `pub async fn stun_public_addr(sock: &tokio::net::UdpSocket, servers: &[SocketAddr], timeout: Duration) -> Option<SocketAddr>` (RFC 5389 Binding Request 직접 작성, XOR-MAPPED-ADDRESS 해석). 서버: `stun.l.google.com:19302`, `stun.cloudflare.com:3478`.
  - `pub fn local_candidates(port: u16) -> Vec<SocketAddr>` (사설 IPv4 주소들)
  - `pub async fn punch(sock: &tokio::net::UdpSocket, targets: &[SocketAddr])` — 각 대상에 20ms 간격으로 10회 4바이트 `b"RMTP"` 전송
  - `pub struct Link { pub conn: quinn::Connection, pub peer_id: Uuid, pub peer_name: String }`
  - `#[async_trait] pub trait Approver: Send + Sync { async fn approve(&self, peer_name: &str, peer_id: Uuid) -> bool; }` — 첫 등록 때만 호출. `link`는 60초 타임아웃을 직접 건다(타임아웃 = 거부). 앱은 승인 창을 띄우는 구현을, 테스트는 항상 true/false/지연 구현을 넘긴다.
  - `pub struct HostHandle` — `host_listen(store: Arc<Mutex<Store>>, signal: Arc<dyn Signal>, approver: Arc<dyn Approver>, cfg: LinkConfig) -> HostHandle`; `fn incoming(&mut self) -> &mut mpsc::Receiver<Link>`; 코드 토픽과 기기 토픽 둘 다 구독. 코드가 바뀌면 `fn code_changed(&self)`로 재구독.
  - `pub async fn viewer_connect_code(store: &Mutex<Store>, signal: Arc<dyn Signal>, code: &DeviceCode, on_waiting_approval: Box<dyn Fn() + Send + Sync>, cfg: LinkConfig) -> Result<Link, ConnectError>` — 승인 대기 상태가 되면 `on_waiting_approval()` 호출(UI 문구 전환용). 성공 시 `Peer`를 저장
  - `pub async fn viewer_connect_saved(store: &Mutex<Store>, signal: Arc<dyn Signal>, peer: &Peer, timeout: Duration) -> Result<Link, ConnectError>`
  - `pub async fn probe_online(signal: Arc<dyn Signal>, me: &Identity, peer: &Peer, timeout: Duration) -> bool` — 봉인된 Ping/Pong
  - `pub enum ConnectError { WrongCode, Offline, NotTrusted, RateLimited, Denied, NoRoute /*신호는 됐지만 직접 연결 실패*/, Other(String) }` — 각각 UI 문구: "코드가 맞지 않습니다" / "컴퓨터가 꺼져 있거나 연결할 수 없습니다" / "이 컴퓨터에서 등록이 해제되었습니다. 코드로 다시 연결하세요" / "잠시 후 다시 시도하세요" / "상대 컴퓨터에서 접속을 허용하지 않았습니다" / "이 네트워크에선 직접 연결이 막혀 있습니다. 중계 서버를 설정하세요"

**신호 흐름 (이 계획이 정함).** 신호 메시지는 `proto`에 `SignalMsg` enum으로 추가:
`SpakeHello{session:u64, reply_topic:String, msg:Vec<u8>}`, `SpakeReply{session:u64, msg:Vec<u8>}`, `Sealed{session:u64, from:Option<Uuid>, reply_topic:Option<String>, body:Vec<u8>}`, `Rejected{session:u64}`, `RateLimited{session:u64}`, `WrongCode{session:u64}`. 호스트가 레이트 리미터에 걸리면 `SpakeReply` 대신 `RateLimited`(평문)를 보내고 뷰어는 `ConnectError::RateLimited`.
봉인 안의 본문: `Offer{device_id, name, fingerprint:[u8;32], candidates:Vec<SocketAddr>}`, `Answer{..같은 필드}`, `PendingApproval`, `Reject{reason: NotTrusted | Denied}`, `Ping{nonce}`, `Pong{nonce}`.

- 코드 첫 연결: 뷰어가 세션용 UDP 소켓을 열고 STUN → 후보 수집 → `reply_topic = "rmt/v1/r/" + 랜덤16hex` 구독 → `code.topic()`에 `SpakeHello` 발행. 호스트: 레이트 리미터 확인 → `SpakeReply` → 양쪽 `seal_key` 확보 → 뷰어가 `Sealed(Offer)` → 호스트 개봉 실패 시 실패 기록 후 평문 `WrongCode{session}` 즉시 발행 → 뷰어 `ConnectError::WrongCode`. 개봉 성공 시 호스트는 봉인된 `PendingApproval`을 보내고(뷰어는 `on_waiting_approval()` 호출, 이후 대기 한도를 70초로 늘림) `approver.approve()`를 60초 제한으로 호출 → 거부/타임아웃이면 봉인된 `Reject{Denied}` → 뷰어 `Denied`. 허용이면 호스트도 세션 소켓 + STUN 후 `Sealed(Answer)` → 호스트는 `TrustedDevice{pair_secret}` 저장, 뷰어는 `Peer` 저장(QUIC 성공 후). 저장된 기기 연결에서는 `approver`를 절대 호출하지 않는다.
- 저장된 기기 연결: 뷰어가 `device_topic(peer.device_id)`에 `Sealed{from: Some(내 id), body: seal(key_from_pair_secret(pair_secret, session), Offer)}`. 호스트가 `find_trusted(from)` 없으면 → 봉인 없이 `Reject{NotTrusted}`를 평문으로 보낼 수 없으므로 `SignalMsg::Rejected{session}`(평문, 정보 없음) 발행 → 뷰어 `NotTrusted`.
- 둘 다 이후: 양쪽이 상대 후보로 `punch` → 소켓을 quinn에 넘김(호스트 = 서버, 뷰어 = 클라이언트) → 뷰어는 모든 후보에 동시에 연결 시도, 첫 성공 사용, 5초 내 실패 시 `NoRoute`.
- QUIC: 양쪽 다 자기 `Identity` 인증서 사용. 서버는 클라이언트 인증서 필수. 커스텀 rustls 검증기는 CA/이름을 보지 않고 `fingerprint_of(end_entity) == 기대 지문`만 확인. ALPN `rmt/1`. 데이터그램 켜기, keep-alive 2초, idle 10초, BBR 혼잡 제어.
- 연결 후 첫 양방향 스트림 = 제어 스트림. 뷰어가 `Control::Hello`를 먼저 보낸다.

- [ ] **Step 1: 실패하는 테스트** — `stun.rs` 단위: Binding Request 바이트 형식(타입 0x0001, 매직 쿠키 0x2112A442), 알려진 XOR-MAPPED-ADDRESS 응답 바이트 → 올바른 `SocketAddr`.
- [ ] **Step 2: 실패하는 통합 테스트** — `tests/loopback.rs` (모두 `MemorySignal`, 임시 디렉터리 두 개, STUN 서버 목록은 빈 값으로 넘겨 로컬 후보만 사용하도록 `LinkConfig` 주입):

```rust
#[tokio::test] async fn code_connect_then_saved_connect() {
    // 호스트 listen → 뷰어 viewer_connect_code(호스트 코드) → Link 양쪽 성립, 서로 이름 확인
    // 뷰어 store에 Peer 1개, 호스트 store에 Trusted 1개
    // 연결 닫고 viewer_connect_saved(peer) → 다시 성립
}
#[tokio::test] async fn wrong_code_reports_wrong_code_within_10s() { /* 다른 코드 → Err(WrongCode), elapsed < 10s, approver 호출 0회 */ }
#[tokio::test] async fn first_connect_asks_approval_once_saved_connect_never() { /* CountingApprover(true): 코드 연결 후 1회, 저장된 기기 연결 2번 더 해도 여전히 1회; on_waiting_approval 1회 호출 */ }
#[tokio::test] async fn denied_approval_reports_denied_and_stores_nothing() { /* Approver(false) → Err(Denied), 양쪽 store에 trusted/peer 없음 */ }
#[tokio::test(start_paused = true)] async fn approval_timeout_is_denial() { /* approve()가 영원히 대기 → 60초 후 Err(Denied) */ }
#[tokio::test] async fn offline_host_reports_offline_within_10s() { /* 호스트 없음 → Err(Offline), elapsed < 10s */ }
#[tokio::test] async fn removed_device_is_rejected() { /* 연결 후 호스트 remove_trusted → saved 연결 Err(NotTrusted) */ }
#[tokio::test] async fn regenerated_code_old_code_fails_saved_still_works() {}
#[tokio::test] async fn probe_online_true_then_false_after_host_stops() {}
```

`LinkConfig { stun_servers: Vec<SocketAddr>, connect_timeout: Duration }`를 위 함수들의 마지막 인자로 추가하고 `LinkConfig::default()`가 실제 STUN 서버와 10초를 갖는다.

- [ ] **Step 3:** `cargo test -p link` → 실패 확인.
- [ ] **Step 4:** `stun.rs`, `punch.rs`, `quic.rs`, `lib.rs` 구현.
- [ ] **Step 5:** `cargo test -p link` → PASS.
- [ ] **Step 6:** 수동 확인(인터넷): `cargo run -p link --example pair -- host` 와 다른 네트워크 PC에서 `-- connect K7M2-...` → "connected to <이름>" 출력. (예제 파일 `crates/link/examples/pair.rs`, MqttSignal 사용.)
- [ ] **Step 7: Commit** `git commit -m "link: STUN, hole punching, pinned QUIC, code and saved connect"`

---

### Task 5: 화면 캡처·인코딩·디코딩 (`media`)

**Files:**
- Create: `crates/media/Cargo.toml`, `crates/media/src/{lib,capture,convert,encode,decode}.rs`, `crates/media/tests/roundtrip.rs`

**Interfaces:**
- Produces:
  - `pub struct Gpu { pub device: ID3D11Device, pub context: ID3D11DeviceContext }` — `Gpu::for_output(display_index: u32) -> Result<Gpu, MediaError>` (해당 모니터가 붙은 어댑터에서 생성, 비디오 지원 플래그)
  - `pub struct Capturer` — `new(gpu: &Gpu, display_index: u32) -> Result<Capturer, MediaError>`, `fn size(&self) -> (u32, u32)`, `fn next_frame(&mut self, timeout_ms: u32) -> Result<CaptureResult, MediaError>`
  - `pub enum CaptureResult { Frame(ID3D11Texture2D /*BGRA, 내부 복사본*/), NoChange, Recreated{width:u32,height:u32} }` — `DXGI_ERROR_ACCESS_LOST`/모드 변경 시 내부에서 duplication을 다시 만들고 `Recreated` 반환(실패하면 200ms 간격 재시도, 에러로 끝내지 않음)
  - 마우스 커서는 캡처 이미지에 합성해서 보낸다(1단계 단순화; `DXGI_OUTDUPL_POINTER_SHAPE_INFO`로 그림).
  - `pub struct Nv12Converter` — `new(gpu, w, h)`, `fn convert(&mut self, bgra: &ID3D11Texture2D) -> Result<ID3D11Texture2D /*NV12*/, MediaError>`
  - `pub struct Encoder` — `new(gpu: &Gpu, width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Encoder, MediaError>`, `fn encode(&mut self, nv12: &ID3D11Texture2D, force_keyframe: bool) -> Result<Option<EncodedFrame>, MediaError>`, `fn set_bitrate(&mut self, kbps: u32)`, `fn is_hardware(&self) -> bool`; `EncodedFrame { data: Vec<u8> /*Annex B*/, keyframe: bool }`
    - 하드웨어 H.264 MFT 우선(`MFTEnumEx` + `MFT_ENUM_FLAG_HARDWARE`, 비동기 MFT 이벤트 처리, `IMFDXGIDeviceManager`), 없으면 소프트웨어 MFT(CPU 복사).
    - 설정: `CODECAPI_AVLowLatencyMode = true`, CBR, B프레임 0, GOP 무한(키프레임은 요청 시 `CODECAPI_AVEncVideoForceKeyFrame`), 프로필 High.
  - `pub struct Decoder` — `new() -> Result<Decoder, MediaError>`, `fn decode(&mut self, annexb: &[u8]) -> Result<Option<Nv12Frame>, MediaError>`; `Nv12Frame { width:u32, height:u32, stride:u32, y: Vec<u8>, uv: Vec<u8> }`
    - MF H.264 디코더 MFT, `CODECAPI_AVLowLatencyMode = true`, 해상도 변경 시 스트림 변경 이벤트를 처리해 새 크기로 출력. 하드웨어 가속(D3D11) 사용 후 CPU로 복사해도 되고, 1080p 한 프레임 디코드+복사가 5ms 이하면 소프트웨어여도 된다.

- [ ] **Step 1: 실패하는 테스트** — `tests/roundtrip.rs`

```rust
#[test] fn encode_decode_solid_color_1080p() {
    let gpu = Gpu::for_output(0).unwrap();
    let bgra = solid_bgra_texture(&gpu, 1920, 1080, [0, 0, 255, 255]); // 빨강
    let mut conv = Nv12Converter::new(&gpu, 1920, 1080).unwrap();
    let mut enc = Encoder::new(&gpu, 1920, 1080, 60, 20_000).unwrap();
    let mut dec = Decoder::new().unwrap();
    let mut got = None;
    for i in 0..10 { if let Some(f) = enc.encode(&conv.convert(&bgra).unwrap(), i == 0).unwrap() {
        if i == 0 { assert!(f.keyframe); }
        if let Some(n) = dec.decode(&f.data).unwrap() { got = Some(n); } } }
    let n = got.expect("decoder produced a frame");
    assert_eq!((n.width, n.height), (1920, 1080));
    let y = n.y[(540 * n.stride + 960) as usize] as i32;
    assert!((y - 63).abs() <= 6, "Y of pure red (BT.709 limited) ≈ 63, got {y}");
}
#[test] fn decoder_follows_resolution_change() { /* 1280x720 키프레임 몇 장 → 1920x1080 키프레임 → 출력 크기 바뀜 */ }
#[test] fn encoder_reports_hardware_on_this_pc() { assert!(Encoder::new(&Gpu::for_output(0).unwrap(), 1920, 1080, 60, 20_000).unwrap().is_hardware()); } // RTX 3070 Ti
#[test] #[ignore] fn capture_returns_frame_of_desktop_size() { /* 실제 데스크톱 필요: Capturer::new(0) → 1초 안에 Frame 또는 NoChange 후 Frame */ }
#[test] fn encode_latency_under_8ms_1080p() { /* 키프레임 이후 30프레임 평균 encode 시간 < 8ms */ }
```

- [ ] **Step 2:** `cargo test -p media` → 실패. **Step 3:** 구현. **Step 4:** `cargo test -p media -- --include-ignored` → PASS.
- [ ] **Step 5:** 수동 확인: `cargo run -p media --example record -- 5` → 5초 캡처해 `out.h264` 저장, `ffplay out.h264`(설치돼 있으면) 또는 다음 Task의 뷰어로 재생. 재생 중 해상도를 바꿔도 끊기지 않고 이어지는지(Review Focus 3).
- [ ] **Step 6: Commit** `git commit -m "media: DXGI capture, NV12 convert, MF H.264 encode/decode"`

---

### Task 6: 입력 (`input`)

**Files:**
- Create: `crates/input/Cargo.toml`, `crates/input/src/{lib,map,inject,hook}.rs`

**Interfaces:**
- Consumes: `proto::{InputEvent, MouseBtn}`
- Produces:
  - `pub struct Rect { pub x: i32, pub y: i32, pub w: i32, pub h: i32 }`
  - `pub fn abs_to_sendinput(x: u16, y: u16, monitor: Rect, virtual_desk: Rect) -> (i32, i32)` — 모니터 안 정규화 좌표 → `MOUSEEVENTF_VIRTUALDESK` 기준 0..=65535 좌표
  - `pub fn view_to_abs(px: f32, py: f32, image: (f32,f32,f32,f32) /*x,y,w,h*/) -> Option<(u16,u16)>` — 뷰어 창 픽셀 → 정규화 좌표, 영상 밖이면 None
  - `pub struct Injector` — `new(monitor: Rect) -> Injector`, `fn set_monitor(&mut self, monitor: Rect)`, `fn inject(&self, ev: &InputEvent) -> Result<(), InputError>`. 키는 `KEYEVENTF_SCANCODE`(+ extended 플래그). 세션 종료 시 `release_all()`로 눌린 키/버튼을 전부 뗀다(눌린 채 끊겨서 Shift가 붙어 있는 문제 방지).
  - `pub struct KeyboardHook` — `install(tx: std::sync::mpsc::Sender<InputEvent>, mode: Arc<AtomicU8>) -> Result<KeyboardHook, InputError>`; `mode`: 0 = 끔(창 포커스 없음), 1 = 일반(창 포커스), 2 = 전체(전체화면 또는 게임 모드). 1·2이면 `WH_KEYBOARD_LL`에서 키를 가로채(로컬 PC에는 안 보냄) `InputEvent::Key`로 보낸다. 단 모드 1에서는 Win 키, Alt+Tab, Alt+Esc는 로컬로 통과(설계서: 전체화면일 때만 원격 전달). 항상 예외: `Ctrl+Alt+Del`(가로챌 수 없음), `Ctrl+Alt+Shift+G`(앱 단축키로 통과). Drop 시 훅 해제. 훅 전용 스레드에서 메시지 루프.
  - 순수 함수 `pub fn should_forward(vk: u32, mods: Mods, mode: u8) -> bool`로 위 규칙을 분리하고 단위 테스트: 모드 1에서 `VK_LWIN` → false, `A` → true; 모드 2에서 `VK_LWIN` → true; `G`+Ctrl+Alt+Shift → 항상 false; 모드 0 → 항상 false.

- [ ] **Step 1: 실패하는 테스트** (`map.rs`)

```rust
#[test] fn abs_maps_primary_monitor_corners() {
    let mon = Rect{x:0,y:0,w:1920,h:1080}; let vd = Rect{x:0,y:0,w:3840,h:1080};
    assert_eq!(abs_to_sendinput(0, 0, mon, vd), (0, 0));
    assert_eq!(abs_to_sendinput(65535, 65535, mon, vd), (32767, 65535));
}
#[test] fn abs_maps_monitor_left_of_primary() { /* mon x=-1920, vd x=-1920 w=3840 → (0,·) 이 vd 왼쪽 끝 */ }
#[test] fn view_to_abs_letterboxed() {
    // 1920x1080 영상이 2000x1200 창에 (40,22.5,1920,1080) 위치로 그려짐
    assert_eq!(view_to_abs(40.0, 22.5, (40.0,22.5,1920.0,1080.0)), Some((0,0)));
    assert_eq!(view_to_abs(10.0, 10.0, (40.0,22.5,1920.0,1080.0)), None);
}
```

- [ ] **Step 2:** 실행 → 실패. **Step 3:** `map.rs` 구현. **Step 4:** PASS.
- [ ] **Step 5:** `inject.rs`, `hook.rs` 구현. 테스트 `#[ignore] inject_moves_cursor`: `MouseAbs{32768,32768}` 주입 후 `GetCursorPos`가 주 모니터 중앙 ±2px.
- [ ] **Step 6:** `cargo test -p input -- --include-ignored` → PASS.
- [ ] **Step 7: Commit** `git commit -m "input: coordinate mapping, SendInput injector, low-level keyboard hook"`

---

### Task 7: 세션 (`session`)

**Files:**
- Create: `crates/session/Cargo.toml`, `crates/session/src/{lib,host,viewer}.rs`, `crates/session/tests/loopback.rs`

**Interfaces:**
- Consumes: `link::Link`, `media::*`, `input::{Injector, Rect}`, `proto::{Control, InputEvent, fragment, Reassembler, encode, decode}`
- Produces:
  - `pub trait FrameSource: Send { fn size(&self) -> (u32,u32); fn next(&mut self, force_key: bool) -> Result<SourceEvent, SessionError>; fn set_bitrate(&mut self, kbps: u32); }` `pub enum SourceEvent { Encoded(EncodedFrame), Idle, Resized{width:u32,height:u32} }`
  - `pub struct DesktopSource` — `new(display_index: u32, fps: u32, kbps: u32) -> Result<Self>`; Capturer+Converter+Encoder 묶음. `Recreated`면 인코더·컨버터를 새 크기로 다시 만들고 `Resized`.
  - `pub trait InputSink: Send { fn inject(&mut self, ev: &InputEvent); fn release_all(&mut self); }` — `Injector`가 구현
  - `pub async fn run_host(link: Link, source: Box<dyn FrameSource>, sink: Box<dyn InputSink>) -> Result<(), SessionError>`
    - 인코딩은 전용 OS 스레드. 프레임마다 `fragment` → `conn.send_datagram`. 데이터그램 송신 버퍼가 차면(`SendDatagramError::TooLarge` 아님, 버퍼 포화) 그 프레임 나머지를 버리고 다음 프레임을 키프레임으로.
    - 연결 직후와 `Resized` 때 `Control::VideoConfig`를 보내고 첫 프레임은 키프레임.
    - `RequestKeyframe` 수신 → 다음 프레임 키프레임(연속 요청은 200ms에 한 번만 반영).
    - `Input` → `sink.inject`. 연결이 끊기거나 `Bye` → `sink.release_all()` 후 종료.
    - `Ping{t}` → 즉시 `Pong{t}`.
  - `pub struct ViewerSession` — `async fn start(link: Link) -> Result<ViewerSession>`; `fn latest_frame(&self) -> Option<Arc<Nv12Frame>>` (항상 가장 최신 1장만 보관, 오래된 건 덮어씀), `fn send_input(&self, ev: InputEvent)`, `fn set_bitrate(&self, kbps: u32)`, `fn stats(&self) -> Stats { rtt_ms: f32, fps: f32, kbps: f32 }`, `fn close(self)`; 디코딩은 전용 스레드. 재조립기가 `needs_keyframe`이면 `RequestKeyframe` 전송(200ms마다 최대 1회). `VideoConfig`를 받으면 `Reassembler::reset()`. 500ms마다 `Ping`.
  - `fn on_frame(&self, cb: Box<dyn Fn() + Send + Sync>)` — 새 프레임이 오면 UI 다시 그리기 요청용

- [ ] **Step 1: 실패하는 테스트** — `tests/loopback.rs` (Task 4의 loopback 헬퍼로 `Link` 한 쌍을 만든다; 헬퍼를 `link`에 `#[doc(hidden)] pub mod testutil`로 노출)

```rust
#[tokio::test] async fn frames_flow_and_input_arrives() {
    // FakeSource: 320x240 단색 프레임을 실제 Encoder로 인코딩(Gpu 사용)해서 내보냄
    // RecordingSink: 받은 InputEvent 기록
    // ViewerSession에서 1초 안에 latest_frame() == Some(320x240)
    // send_input(Key{scancode:0x1E,..}) → 1초 안에 sink 기록에 존재
}
#[tokio::test] async fn resize_reaches_viewer() { /* FakeSource가 Resized{640,480} → viewer frame 크기 640x480 */ }
#[tokio::test] async fn dropped_datagrams_recover_via_keyframe() { /* FakeSource 래퍼가 프레임 하나의 조각 일부를 버림 → 2초 안에 다시 새 프레임 수신, source가 force_key=true 호출받음 */ }
#[tokio::test] async fn disconnect_releases_keys() { /* viewer close → sink.release_all 호출됨 */ }
#[tokio::test] async fn stats_report_rtt() { /* 2초 후 stats().rtt_ms > 0 */ }
```

- [ ] **Step 2:** 실패 확인. **Step 3:** 구현. **Step 4:** `cargo test -p session` → PASS.
- [ ] **Step 5: Commit** `git commit -m "session: host loop and viewer session over QUIC datagrams"`

---

### Task 8: 앱 화면 (`app`)

**Files:**
- Create: `app/Cargo.toml`, `app/src/{main,state,render}.rs`, `app/src/ui/{mod,home,session}.rs`
- 실행 파일 이름 `remote.exe` (`[[bin]] name = "remote"`), 콘솔 창 없음(`#![windows_subsystem = "windows"]`), 한국어 글꼴: 시스템 `C:\Windows\Fonts\malgun.ttf`를 egui 글꼴에 추가.

**Interfaces:**
- Consumes: 위 모든 크레이트
- Produces:
  - `struct AppState` — tokio 런타임(백그라운드 스레드), `Store`, `MqttSignal`, `HostHandle`(앱이 켜져 있는 동안 항상 접속을 받음; 받은 `Link`마다 `run_host(DesktopSource::new(0, 60, 20_000), Injector)` 실행), 현재 열린 `ViewerSession` 목록, 피어별 온라인 상태(10초마다 `probe_online`).
  - `render::VideoCallback` — `egui_wgpu::CallbackTrait` 구현. Y(R8Unorm)·UV(Rg8Unorm) 텍스처를 프레임 크기가 바뀔 때만 다시 만들고 매 프레임 `queue.write_texture`. WGSL: BT.709 limited range NV12 → RGB.

```
// BT.709 limited → RGB
y = (Y - 16/255) * 1.164383
u = U - 0.5 ; v = V - 0.5
r = y + 1.792741 * v
g = y - 0.213249 * u - 0.532909 * v
b = y + 2.112402 * u
```

**메인 화면 (`ui/home.rs`)** — 설계서 6장 스케치 그대로:
- 맨 위 "이 컴퓨터 코드: `XXXX-XXXX-XXXX`" + [복사] + [새로 만들기](확인 창: "새 코드를 만들면 옛 코드로는 새로 연결할 수 없습니다. 이미 등록된 컴퓨터는 그대로 유지됩니다.").
- 코드 입력칸 + [연결]. Enter로도 연결. 연결 중엔 버튼이 "연결 중…" + 취소, 승인 대기 상태가 되면 "상대 컴퓨터에서 승인을 기다리는 중…". 실패 시 입력칸 아래에 `ConnectError` 문구(Task 4).
- **승인 창 (`Approver` 구현)**: 첫 등록 요청이 오면 메인 창을 앞으로 가져오고(최소화 상태면 복원) 가운데에 모달: "'<이름>'이(가) 이 컴퓨터를 원격 조작하려고 합니다. 허용하면 앞으로는 묻지 않고 바로 접속됩니다." [허용] [거부] + 남은 시간(60초) 표시. 응답은 `oneshot` 채널로 `link`에 돌려준다.
- "내 컴퓨터" 카드 목록: 🟢/⚫ + 이름. 더블클릭 → `viewer_connect_saved`. 우클릭 메뉴: 이름 바꾸기 / 삭제(확인 창).
- "이 컴퓨터를 조작할 수 있는 기기" 접이식 목록 + 각 항목 [삭제] (호스트 쪽 `remove_trusted`, 3단계에서 트레이로도 노출).
- 누가 이 PC에 접속 중이면 상단에 "지금 '<이름>'이(가) 이 컴퓨터에 접속 중" + [끊기].

**접속 화면 (`ui/session.rs`)** — 세션마다 별도 OS 창(`ctx.show_viewport_immediate`), 제목 = 상대 이름:
- 영상이 창을 꽉 채우되 비율 유지(레터박스 검정).
- 마우스가 창 위쪽 가운데 40px 안에 오면 얇은 바 표시: [전체화면] [게임 모드] [화질: 자동▾ (선명/자동/빠름)] [끊기]. 그 외엔 숨김.
- 오른쪽 아래에 작게 `12 ms · 60 fps` (stats).
- 입력: 창이 포커스이고 영상 위일 때 `egui::Event::PointerMoved` → `view_to_abs` → `MouseAbs`, 버튼, 휠(`MouseWheel` 델타를 120 단위 정수로) 전송. 키보드는 `KeyboardHook` 사용(mode = 포커스 없음 0 / 포커스 1 / 전체화면·게임 모드 2), egui 키 이벤트는 쓰지 않음.
- 게임 모드(`Ctrl+Alt+Shift+G` 또는 버튼): `ViewportCommand::CursorGrab(Locked)` + `CursorVisible(false)`, `egui::Event::MouseMoved(delta)` → `MouseRel{dx,dy}`(반올림 누적, 소수 버리지 않음). 해제 시 원래대로. 게임 모드 켜질 때 화면 가운데에 2초간 "게임 모드 — Ctrl+Alt+Shift+G로 해제" 안내.
- 창 닫기 / [끊기] → `ViewerSession::close()`.
- 연결 끊김 시 영상 위에 "연결이 끊어졌습니다" + [다시 연결] [닫기].

- [ ] **Step 1:** `app` 뼈대 + 렌더러. 테스트(`render.rs` 단위): CPU로 같은 공식을 구현한 `nv12_to_rgb(y,u,v) -> [u8;3]`이 Y=63,U=102,V=240 → 빨강 ±3 (WGSL과 같은 상수를 공유하는 `const`로 두고 셰이더 문자열에 `format!`으로 삽입해 둘이 어긋나지 않게).
- [ ] **Step 2:** `cargo test -p app` → 실패 확인 → 구현 → PASS.
- [ ] **Step 3:** 메인 화면, 접속 화면, 상태 연결 구현.
- [ ] **Step 4: 수동 검증 (같은 PC)** — 디버그용 환경변수 `REMOTE_DATA_DIR`로 데이터 폴더를 바꿔 인스턴스 두 개 실행: A의 코드를 B에 입력 → B에 A의 화면이 뜬다(거울 화면이면 정상). 마우스 움직임·클릭·타자 확인. 창을 닫고 카드 더블클릭으로 재접속.
- [ ] **Step 5: 수동 검증 (다른 PC, 다른 네트워크)** — 휴대폰 핫스팟에 연결한 노트북 ↔ 집 PC:
  - 코드 입력 → 원격 PC에 승인 창 → [허용] → 화면 표시, 목록에 저장됨. [거부]하면 "허용하지 않았습니다" 문구
  - 창 닫고 카드 더블클릭 → 승인 창 없이 바로 화면 표시
  - 일반 게임 하나(예: 마우스 시점 게임)에서 게임 모드로 시점 회전이 되고 끊김 없이 플레이 가능, 표시 지연 수치 확인
  - 원격 PC 해상도 변경 → 화면 이어짐 (Review Focus 3)
  - 원격 PC에서 기기 삭제 → 재접속 시 "등록이 해제되었습니다" (Review Focus 5)
  - 원격 PC 앱 종료 → 10초 안에 카드 ⚫, 더블클릭 시 "꺼져 있거나…" (Review Focus 2)
  - 핫스팟 환경에서 직접 연결이 실패하면 `NoRoute` 문구가 나오는지 기록(실패율은 3단계 중계 서버 필요성 판단 자료)
- [ ] **Step 6: Commit** `git commit -m "app: home screen, session viewer, game mode"`

---

## 다음 계획 (이 문서 범위 밖)

- `docs/superpowers/plans/…-remote-phase2-files-audio.md`: 파일 끌어다 놓기·[파일 보내기]·파일 복사/붙여넣기(가상 파일 `IDataObject` + `CFSTR_FILECONTENTS`로 붙여넣는 순간 스트리밍), 텍스트 클립보드, WASAPI 루프백 소리 + Opus, 화질 자동 조절, 120fps
- `docs/superpowers/plans/…-remote-phase3-service-install.md`: Windows 서비스(SYSTEM) + 활성 세션 도우미 실행으로 잠금 화면·UAC 조작, 트레이, 설치 파일(SmartScreen·Defender 안내 포함), 선택형 중계 서버(신호 + 데이터 중계)
