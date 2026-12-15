# 원격 프로그램 3단계(서비스·로그인 화면·UAC·설치) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 접속받는 PC를 부팅 직후부터, Windows 로그인/잠금 화면과 UAC 창에서도 원격으로 보고 조작할 수 있게 한다 (사용자가 로그인하지 않아도).

**Architecture:** `remote.exe` 하나가 역할 셋을 맡는다. `--service`(LocalSystem 서비스 "RemoteDesktopHost")는 현재 콘솔 세션에 `--agent`를 하나만 띄워 두는 일만 한다. `--agent`(SYSTEM, 콘솔 세션)가 호스트 역할 전부(신호·`link::host_listen`·`session::run_host`·입력 주입)를 머신 저장소 `%ProgramData%\Remote\`로 하고, 캡처·입력 스레드는 입력 데스크톱(Default ↔ Winlogon)을 따라간다. 기본 실행(앱/UI)은 제어 파이프 `\\.\pipe\remote-desktop-control`이 있으면 "서비스 모드"로 호스트 쪽 화면(코드, 등록 기기, 접속 중, 승인 창)을 파이프로 처리하고, 없으면 지금처럼 자기 안에서 호스트를 돌린다(포터블/개발). 영상은 에이전트 → QUIC으로 바로 나가며 파이프를 거치지 않는다.

**Tech Stack:** 기존(Rust stable MSVC, tokio, quinn+rustls(ring), postcard+serde, `windows` 0.101, eframe 0.38) + tokio named pipe(`tokio` `net` 기능), `windows-service` 0.8(SCM 디스패처·서비스 등록).

**Spec:** `docs/superpowers/specs/2026-12-14-remote-desktop-design.md` — "자동 실행", "설치", §8(프로그램 하나에 역할 3개). 1단계 계획 `docs/superpowers/plans/2026-12-14-remote-phase1-core.md`의 구조·이름을 그대로 쓴다.

**이 계획의 범위 밖:** 트레이 아이콘, 중계 서버, 소리·클립보드·파일.

## Global Constraints

- Windows 10/11 64비트. 툴체인 `stable-x86_64-pc-windows-msvc` (`rust-toolchain.toml`). 파일은 LF.
- TLS/암호는 ring만 (aws-lc 금지: 경로에 한글이 있어 NASM 빌드가 깨진다). 새 의존성이 aws-lc-rs를 끌어오면 안 된다 (`cargo tree -i aws-lc-rs`가 비어 있어야 함).
- UI 문구는 한국어. 승인 문구·60초 제한·"승인은 첫 등록 때만"은 1단계 그대로.
- 지연 최우선: 에이전트 경로는 영상에 프레임 복사나 IPC를 더하지 않는다. 영상은 에이전트 → QUIC 직행. 파이프에는 상태·명령·승인만 흐른다.
- 디버그용 훅(`REMOTE_AUTO_APPROVE`, `--connect` 등)은 `#[cfg(debug_assertions)]` 안에만.
- 이름 고정값: 서비스 이름 `RemoteDesktopHost`, 표시 이름 `원격 호스트`, 파이프 `\\.\pipe\remote-desktop-control`, 설치 위치 `%ProgramFiles%\Remote`, 머신 데이터 `%ProgramData%\Remote\`(identity.json, trusted.json, agent.log, service.log), 사용자 데이터 `%APPDATA%\Remote\`(identity.json, peers.json, remote.log — 뷰어 쪽, 지금 그대로).
- 머신 데이터 폴더 ACL: SDDL `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)` (SYSTEM·Administrators 모두 허용, Users 없음, 상속 끊음).
- 파이프 보안 설명자: SDDL `D:P(A;;GA;;;SY)(A;;GRGW;;;IU)` (SYSTEM 전체, INTERACTIVE 읽기/쓰기), 원격 클라이언트 거부.
- 개발 환경은 관리자 권한이 없고 SYSTEM/서비스를 돌릴 수 없다. 순수 로직은 단위 테스트, 파이프·에이전트·UI는 비관리자로 한 PC에서 끝까지 돌려 본다(환경 변수 `REMOTE_DATA_DIR`, `REMOTE_PIPE_NAME`). 서비스·SYSTEM·로그인 화면 동작은 가짜 자동 테스트 대신 Task 8의 수동 점검표로 확인한다.
- 개발 환경 변수: `REMOTE_DATA_DIR`(데이터 폴더 바꾸기; 에이전트와 앱 각각), `REMOTE_PIPE_NAME`(파이프 이름 바꾸기; 설정되면 파이프 서버 SYSTEM 확인을 건너뛴다).

## Review Focus

1. **에이전트가 재시작되거나(세션 전환·크래시·서비스 재시작) 파이프가 끊김** → UI는 멈추거나 포터블 모드로 바뀌지 않고 "원격 서비스에 연결하는 중…"을 보이며 다시 붙고, 떠 있던 승인 창은 닫힌다(에이전트 쪽은 거부 처리). Task 4에 테스트.
2. **승인이 필요한데 화면 앞 UI가 없음(로그인 화면, UI 미실행)** → 60초를 기다리지 않고 즉시 거부, 뷰어는 바로 "거부" 안내. 이미 등록된 기기는 승인 없이 접속. Task 3에 테스트.
3. **UI 둘(빠른 사용자 전환)이 같은 승인에 답함** → 콘솔 세션 쪽이 먼저 받고, 먼저 온 답만 유효, 나머지 창은 닫힘. Task 1(라우터), Task 3(서버)에 테스트.
4. **접속 중 UAC 창/잠금 화면으로 데스크톱 전환** → 영상이 이어지고(재구성 + 새 `VideoConfig`) 입력도 새 데스크톱으로 들어감; 비관리자 개발 실행에서는 Winlogon을 열 수 없어도 기존 화면을 계속 보낸다. Task 2에 순수 결정 테스트, Task 8에 수동 점검.
5. **예전 사용자별 설치에서 업데이트** → 코드와 등록 기기가 그대로 남고, 이미 머신 저장소가 있으면 절대 덮어쓰지 않음; 사용자별 설치 흔적(자동 실행·앱 목록·바로 가기·폴더)은 사라짐. Task 7에 테스트.

---

## File Structure

```
crates/control/                 새 크레이트: 앱 ↔ 에이전트 제어 파이프
  src/lib.rs                    재내보내기, pipe_name(), 상수
  src/msg.rs                    ClientMsg / ServerMsg / HostStatus … (serde)
  src/frame.rs                  u32 LE 길이 + postcard 읽기/쓰기
  src/route.rs                  승인 대상 고르기, 승인 상태 기계 (순수)
  src/server.rs                 ControlServer (tokio named pipe, SDDL)
  src/client.rs                 ControlClient, probe, 서버 SYSTEM 확인
  tests/pipe.rs                 서버+클라이언트 둘 실제 파이프 왕복
crates/desktop/                 새 크레이트: 입력 데스크톱 따라가기
  src/lib.rs                    decide() (순수), follow_input_desktop()
crates/media/src/capture.rs     open() 앞에서 데스크톱 따라가기
crates/input/src/follow.rs      DesktopInjector: 전용 입력 스레드 + 데스크톱 따라가기
crates/proto/src/msg.rs         Control::HostCaps, Control::SecureAttention (끝에 추가)
crates/session/src/{lib,host,viewer}.rs   SAS 전달, HostCaps 송수신
crates/pairing/src/store.rs     (변경 없음; Store::open(dir) 그대로 사용)
app/src/main.rs                 역할 분기: --service / --agent / 기본
app/src/hostside.rs             state.rs에서 뺀 호스트 쪽(신호 연결, 세션 수락, host_session) — 앱·에이전트 공용
app/src/hosts.rs                (그대로) HostRegistry
app/src/agent/mod.rs            --agent: 머신 저장소, 파이프 서버, 명령 처리, 종료 신호
app/src/agent/datadir.rs        머신 데이터 폴더 위치·ACL
app/src/service/mod.rs          --service: SCM 디스패처, 이벤트 루프
app/src/service/policy.rs       Supervisor/Backoff (순수)
app/src/service/spawn.rs        토큰 복제 + CreateProcessAsUserW
app/src/sas.rs                  SendSAS (sas.dll 동적 로드), is_local_system()
app/src/mode.rs                 HostMode 고르기 (순수) + 서비스 설치 여부 조회
app/src/state.rs                HostLink { Local, Service }로 호스트 쪽 추상화
app/src/approve.rs              UiApprover (포터블), 서비스 모드 승인 연결
app/src/logfile.rs              로그 파일 이름 인자화 (remote.log / agent.log)
app/src/ui/home.rs              HostView로 코드·등록 기기·접속 중 표시
app/src/ui/session.rs           [Ctrl+Alt+Del] 버튼
installer/src/{main,paths,sys}.rs   머신 전체 설치로 재작성
installer/src/service.rs        서비스 등록/중지/시작/삭제
installer/src/migrate.rs        사용자별 설치 정리, 데이터 옮기기
installer/src/shell.rs          관리자 아닌 상태로 UI 실행 (셸 경유)
installer/setup.exe.manifest    requireAdministrator
docs/manual-tests/phase3-service.md   수동 점검표
README.md                       설치 안내 갱신
```

---

### Task 1: 제어 파이프 프로토콜과 승인 라우팅 (`control`)

**Files:**
- Create: `crates/control/Cargo.toml`, `crates/control/src/{lib,msg,frame,route,server,client}.rs`, `crates/control/tests/pipe.rs`
- Modify: `Cargo.toml` (워크스페이스는 `crates/*` 이미 포함; 의존성만)

**Interfaces:**
- Consumes: `uuid`, `serde`, `postcard`(workspace), `tokio`(`net`, `io-util`, `rt`, `sync`, `time`, `macros` 기능), `windows`(`Win32_Security`, `Win32_Security_Authorization`, `Win32_System_Pipes`, `Win32_System_Threading`, `Win32_System_RemoteDesktop`, `Win32_Foundation`).
- Produces:
  - `pub const DEFAULT_PIPE: &str = r"\\.\pipe\remote-desktop-control";` `pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GRGW;;;IU)";` `pub const PROTOCOL_VERSION: u32 = 1;` `pub const MAX_FRAME: usize = 64 * 1024;` `pub const APPROVAL_TIMEOUT_MS: u32 = 60_000;`
  - `pub fn pipe_name() -> (String, bool)` — `REMOTE_PIPE_NAME`이 있으면 `(그 값, true)`, 없으면 `(DEFAULT_PIPE, false)`. 두 번째 값 = 개발용 덮어쓰기.
  - `msg.rs`:
    - `pub enum ClientMsg { Hello { version: u32 }, RegenerateCode, RemoveTrusted { device_id: Uuid }, Disconnect { session: u64 }, Answer { approval: u64, allow: bool } }`
    - `pub enum ServerMsg { Status(HostStatus), Approval(ApprovalPrompt), ApprovalClosed { approval: u64 }, VersionMismatch { server: u32 } }`
    - `pub struct HostStatus { pub code: String /* 표시형 XXXX-XXXX-XXXX */, pub trusted: Vec<TrustedView>, pub sessions: Vec<SessionView>, pub net: NetState, pub sas: bool }`
    - `pub struct TrustedView { pub device_id: Uuid, pub name: String }`, `pub struct SessionView { pub id: u64, pub name: String }`, `pub enum NetState { Starting, Ready, Offline(String) }`
    - `pub struct ApprovalPrompt { pub approval: u64, pub name: String, pub peer_id: Uuid, pub replaces: bool, pub timeout_ms: u32 }` (시각 대신 남은 ms: 프로세스끼리 `Instant`를 공유할 수 없다)
    - 모두 `Debug, Clone, PartialEq, Serialize, Deserialize`.
  - `frame.rs`: `pub async fn write_msg<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, m: &T) -> io::Result<()>`, `pub async fn read_msg<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> io::Result<Option<T>>` — `u32` LE 길이 + postcard; 깨끗한 EOF는 `Ok(None)`, 길이 > `MAX_FRAME`이나 해석 실패는 `ErrorKind::InvalidData`.
  - `route.rs`:
    - `pub struct ClientInfo { pub id: u64, pub session: u32 }`
    - `pub fn approval_targets(clients: &[ClientInfo], console: Option<u32>) -> Vec<u64>` — 콘솔 세션의 클라이언트가 있으면 그들만, 없으면 모든 클라이언트, 아무도 없으면 빈 목록.
    - `pub struct Approvals` — `new() -> Self`; `fn open(&mut self, targets: Vec<u64>) -> Option<u64>`(빈 목록이면 `None` = 즉시 거부); `fn answer(&mut self, approval: u64, from: u64, allow: bool) -> Option<Resolved>`; `fn client_gone(&mut self, client: u64) -> Vec<Resolved>`(대상이 모두 사라진 승인은 거부로 끝남); `fn cancel(&mut self, approval: u64) -> Option<Resolved>`(시간 초과).
    - `pub struct Resolved { pub approval: u64, pub allow: bool, pub close_for: Vec<u64> /* ApprovalClosed를 보낼 다른 대상들 */ }`
  - `server.rs`:
    - `pub struct ControlServer` — `pub fn bind(name: &str, console: Arc<dyn Fn() -> Option<u32> + Send + Sync>) -> io::Result<(ControlServer, mpsc::UnboundedReceiver<HostCommand>)>`: 첫 인스턴스를 `first_pipe_instance(true)`·`PIPE_SDDL`·`reject_remote_clients(true)`로 만든다. 다른 서버가 이미 있으면 `ErrorKind::AddrInUse`. 접속마다 다음 인스턴스를 새로 만든다(여러 클라이언트). 클라이언트 세션은 `GetNamedPipeClientSessionId`.
    - `pub fn set_status(&self, s: HostStatus)` — 저장하고 모든 클라이언트에 `Status`를 민다. 새 클라이언트는 `Hello` 직후 마지막 `Status`를 받는다.
    - `pub async fn ask_approval(&self, name: &str, peer_id: Uuid, replaces: bool) -> bool` — `approval_targets` → `Approvals::open`; 대상 없음 → 즉시 `false`. `APPROVAL_TIMEOUT_MS` 뒤 `cancel` → `false`. 결정되면 나머지 대상에 `ApprovalClosed`.
    - `pub enum HostCommand { RegenerateCode, RemoveTrusted(Uuid), Disconnect(u64) }`
    - `Hello.version != PROTOCOL_VERSION`이면 `VersionMismatch { server }`를 보내고 끊는다.
  - `client.rs`:
    - `pub enum PipeProbe { Present, Absent }`, `pub fn probe(name: &str) -> PipeProbe` — 열기 성공 또는 `ERROR_PIPE_BUSY` = `Present`, `ERROR_FILE_NOT_FOUND` = `Absent`.
    - `pub fn server_trusted(server_is_system: bool, dev_override: bool) -> bool` = `server_is_system || dev_override`.
    - `pub struct ControlClient` — `pub async fn connect(name: &str, dev_override: bool) -> io::Result<(ControlClient, mpsc::UnboundedReceiver<ServerMsg>)>`: 연결 → `GetNamedPipeServerProcessId` → 그 프로세스 토큰 사용자가 `WinLocalSystemSid`인지 확인 → `server_trusted`가 거짓이면 `PermissionDenied`로 끊음 → `Hello` 전송. 받기 작업이 끝나면(서버 끊김) 수신 채널이 닫힌다.
    - `pub fn send(&self, m: ClientMsg)`.

- [ ] **Step 1: 실패하는 테스트** — `msg.rs`·`frame.rs`·`route.rs`

```rust
// msg.rs: 모든 변형 왕복 (1단계 msg.rs의 rt() 방식)
#[test] fn client_and_server_msgs_roundtrip() { /* ClientMsg 5개, ServerMsg 4개, NetState 3개 모두 decode(encode(x)) == x */ }

// frame.rs (tokio::io::duplex로)
#[tokio::test] async fn frames_roundtrip_back_to_back() {
    let (mut a, mut b) = tokio::io::duplex(1 << 16);
    write_msg(&mut a, &ClientMsg::RegenerateCode).await.unwrap();
    write_msg(&mut a, &ClientMsg::Answer { approval: 7, allow: true }).await.unwrap();
    drop(a);
    assert_eq!(read_msg::<_, ClientMsg>(&mut b).await.unwrap(), Some(ClientMsg::RegenerateCode));
    assert_eq!(read_msg::<_, ClientMsg>(&mut b).await.unwrap(), Some(ClientMsg::Answer { approval: 7, allow: true }));
    assert_eq!(read_msg::<_, ClientMsg>(&mut b).await.unwrap(), None);
}
#[tokio::test] async fn oversized_frame_is_invalid_data() {
    let (mut a, mut b) = tokio::io::duplex(64);
    a.write_all(&((MAX_FRAME as u32 + 1).to_le_bytes())).await.unwrap();
    assert_eq!(read_msg::<_, ClientMsg>(&mut b).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
}

// route.rs
#[test] fn console_clients_first() {
    let c = [ClientInfo { id: 1, session: 1 }, ClientInfo { id: 2, session: 2 }, ClientInfo { id: 3, session: 2 }];
    assert_eq!(approval_targets(&c, Some(2)), vec![2, 3]);
    assert_eq!(approval_targets(&c, Some(5)), vec![1, 2, 3]); // 콘솔에 UI 없음 → 전부
    assert_eq!(approval_targets(&c, None), vec![1, 2, 3]);
    assert!(approval_targets(&[], Some(1)).is_empty());
}
#[test] fn no_targets_means_no_approval() { assert_eq!(Approvals::new().open(vec![]), None); }
#[test] fn first_answer_wins_and_closes_others() {
    let mut a = Approvals::new();
    let id = a.open(vec![2, 3]).unwrap();
    let r = a.answer(id, 3, true).unwrap();
    assert_eq!((r.allow, r.close_for), (true, vec![2]));
    assert!(a.answer(id, 2, false).is_none());          // 늦은 답은 무시
}
#[test] fn answer_from_non_target_is_ignored() { /* open(vec![2]) 후 answer(id, 9, true) → None, 이후 answer(id, 2, false) → Some(allow false) */ }
#[test] fn all_targets_gone_denies() {
    let mut a = Approvals::new();
    let id = a.open(vec![2, 3]).unwrap();
    assert!(a.client_gone(2).is_empty());
    let r = a.client_gone(3);
    assert_eq!(r.len(), 1); assert_eq!((r[0].approval, r[0].allow), (id, false));
}
#[test] fn cancel_closes_for_every_target() { /* open(vec![2,3]) → cancel(id) == Some(Resolved{allow:false, close_for:[2,3]}) */ }
#[test] fn server_trust_rule() { assert!(server_trusted(true, false)); assert!(server_trusted(false, true)); assert!(!server_trusted(false, false)); }
```

- [ ] **Step 2:** `cargo test -p control` → 컴파일 실패 확인.
- [ ] **Step 3:** `msg.rs`, `frame.rs`, `route.rs`, `client.rs`의 `server_trusted` 구현. `cargo test -p control --lib` → PASS.
- [ ] **Step 4: 실패하는 통합 테스트** — `tests/pipe.rs` (파이프 이름 `\\.\pipe\remote-test-<uuid>`, `console` 클로저는 `Arc<AtomicU32>`를 읽음 — 기본값은 `ProcessIdToSessionId(GetCurrentProcessId())`로 얻은 이 프로세스의 세션, `dev_override = true`)

```rust
#[tokio::test] async fn status_reaches_every_client_and_late_joiners() { /* bind, set_status(s1), client A 연결 → 첫 메시지 Status(s1); set_status(s2) → A가 s2; client B 연결 → B 첫 메시지 s2 */ }
#[tokio::test] async fn commands_are_forwarded() { /* A.send(RemoveTrusted(id)) → HostCommand::RemoveTrusted(id), Disconnect(4) → Disconnect(4), RegenerateCode → RegenerateCode */ }
#[tokio::test] async fn approval_goes_to_console_client_first_answer_wins() {
    // A·B 둘 다 같은 세션(이 프로세스의 세션) → 콘솔 = 그 세션 → 둘 다 Approval 받음
    // ask_approval를 spawn; A가 Answer{allow:true} → 결과 true; B는 ApprovalClosed{approval}
}
#[tokio::test] async fn approval_without_clients_is_denied_at_once() {
    let t = Instant::now();
    assert!(!server.ask_approval("노트북", Uuid::new_v4(), false).await);
    assert!(t.elapsed() < Duration::from_secs(1));
}
#[tokio::test] async fn client_disconnect_denies_its_pending_approval() { /* 클라이언트 하나, Approval 받은 뒤 클라이언트 drop → ask_approval == false, 1초 안에 */ }
#[tokio::test] async fn second_server_on_same_name_fails() { assert_eq!(ControlServer::bind(&name, c.clone()).unwrap_err().kind(), io::ErrorKind::AddrInUse); }
#[tokio::test] async fn probe_sees_server() { assert!(matches!(probe(&name), PipeProbe::Present)); assert!(matches!(probe(r"\\.\pipe\remote-test-none"), PipeProbe::Absent)); }
#[tokio::test] async fn version_mismatch_is_reported() { /* 클라이언트 없이 raw 파이프로 Hello{version:99} → VersionMismatch{server:1} 후 EOF */ }
```

- [ ] **Step 5:** `cargo test -p control --test pipe` → 실패 확인.
- [ ] **Step 6:** `server.rs`, `client.rs` 구현. 보안 설명자: `ConvertStringSecurityDescriptorToSecurityDescriptorW(PIPE_SDDL)` → `SECURITY_ATTRIBUTES` → `ServerOptions::create_with_security_attributes_raw`. 서버는 클라이언트마다 tokio 작업 하나(읽기 루프 + 보낼 채널), 공유 상태는 `Mutex<Inner { clients: HashMap<u64, (u32 session, UnboundedSender<ServerMsg>)>, approvals: Approvals, waiters: HashMap<u64, oneshot::Sender<bool>>, status: Option<HostStatus> }>`.
- [ ] **Step 7:** `cargo test -p control` → 전부 PASS. `cargo tree -p control -i aws-lc-rs` → 없음.
- [ ] **Step 8: Commit** `git add crates/control Cargo.lock && git commit -m "control: agent control pipe protocol, server, client, approval routing"`

---

### Task 2: 입력 데스크톱 따라가기 (캡처·입력)

**Files:**
- Create: `crates/desktop/Cargo.toml`, `crates/desktop/src/lib.rs`, `crates/input/src/follow.rs`
- Modify: `crates/media/Cargo.toml`, `crates/media/src/capture.rs` (`open()`), `crates/input/Cargo.toml`, `crates/input/src/lib.rs`, `crates/session/src/lib.rs` (`InputSink for DesktopInjector`)

**Interfaces:**
- Consumes: `input::Injector`, `input::Rect`, `media::Capturer::open` (내부).
- Produces:
  - `desktop::Action { Keep, Switch }`; `pub fn decide(thread: Option<&str>, input: Option<&str>) -> Action` — 입력 데스크톱 이름을 모르면(`None`, 열 권한 없음) `Keep`; 둘이 대소문자 무시로 같으면 `Keep`; 다르면 `Switch`.
  - `pub fn input_desktop_name() -> Option<String>` (`OpenInputDesktop(0, false, GENERIC_READ|DESKTOP_SWITCHDESKTOP…)` + `GetUserObjectInformationW(UOI_NAME)`), `pub fn thread_desktop_name() -> Option<String>` (`GetThreadDesktop(GetCurrentThreadId())`).
  - `pub fn follow_input_desktop() -> Result<bool, DesktopError>` — `decide`가 `Switch`면 입력 데스크톱을 `DESKTOP_READOBJECTS|DESKTOP_WRITEOBJECTS|DESKTOP_CREATEWINDOW|DESKTOP_HOOKCONTROL|DESKTOP_JOURNALPLAYBACK|DESKTOP_SWITCHDESKTOP|GENERIC_WRITE`로 열어 `SetThreadDesktop`; 성공하면 `true`. 새 핸들은 스레드 로컬에 보관하고 이전 핸들은 전환 성공 뒤 닫는다. 이 함수를 부르는 스레드는 창·훅이 없어야 한다(문서 주석에 명시).
  - `input::DesktopInjector` — `pub fn new(monitor: Rect) -> DesktopInjector`: 전용 스레드 `"input-inject"`를 띄우고 그 안에서 `Injector`를 소유. `inject(&self, ev)`, `release_all(&self)`, `set_monitor(&mut self, r)`는 `std::sync::mpsc`로 스레드에 넘긴다(복사 없는 작은 enum). 스레드는 이벤트를 받을 때 마지막 확인 뒤 50 ms가 지났거나 직전 `SendInput`이 실패했으면 `follow_input_desktop()`을 먼저 부른다. Drop = `release_all` 후 스레드 종료.
  - `impl session::InputSink for input::DesktopInjector` (기존 `Injector` 구현과 같은 모양).
- 캡처: `Capturer::open()`이 `DuplicateOutput` 직전에 `desktop::follow_input_desktop()`을 부른다(실패는 로그만). `open()`은 처음 생성과 `try_recreate`(ACCESS_LOST, 데스크톱 전환) 둘 다에서 불리므로 UAC/잠금 화면 전환 → ACCESS_LOST → 새 데스크톱에서 재생성 → `Recreated` → 세션이 `VideoConfig`를 다시 보내는 기존 흐름을 그대로 탄다. `Pipeline::build`는 `DesktopSource::new`의 `spawn_blocking` 스레드와 `session-encode` 스레드에서 돌며, 둘 다 창이 없다.

- [ ] **Step 1: 실패하는 테스트** — `crates/desktop/src/lib.rs`

```rust
#[test] fn unknown_input_desktop_keeps_current() { assert_eq!(decide(Some("Default"), None), Action::Keep); }
#[test] fn same_desktop_keeps() { assert_eq!(decide(Some("Default"), Some("default")), Action::Keep); }
#[test] fn uac_or_lock_screen_switches() {
    assert_eq!(decide(Some("Default"), Some("Winlogon")), Action::Switch);
    assert_eq!(decide(Some("Winlogon"), Some("Default")), Action::Switch);
    assert_eq!(decide(None, Some("Default")), Action::Switch);
}
#[test] fn this_thread_is_on_default() { assert_eq!(thread_desktop_name().as_deref().map(str::to_lowercase).as_deref(), Some("default")); }
#[test] fn follow_on_same_desktop_is_noop() { assert_eq!(follow_input_desktop().unwrap(), false); }
```

- [ ] **Step 2:** `cargo test -p desktop` → 실패 확인.
- [ ] **Step 3:** `crates/desktop` 구현 (`windows` 기능 `Win32_System_StationsAndDesktops`, `Win32_System_Threading`, `Win32_Foundation`).
- [ ] **Step 4:** `cargo test -p desktop` → PASS.
- [ ] **Step 5: 실패하는 테스트** — `crates/input/src/follow.rs`

```rust
#[test] fn release_all_reaches_the_inject_thread() { /* DesktopInjector::new(rect); 키 하나 기록용 테스트 훅(cfg(test) 전용 카운터)으로 release_all 후 추적 목록이 비는지 */ }
#[test] fn drop_joins_the_thread() { /* new → drop → 스레드가 1초 안에 끝남 (JoinHandle::is_finished) */ }
#[test] #[ignore] fn inject_moves_cursor_via_thread() { /* inject.rs의 inject_moves_cursor와 같은 확인, DesktopInjector로 */ }
```

- [ ] **Step 6:** `follow.rs` 구현, `lib.rs`에서 `pub use follow::DesktopInjector;`, session에 `InputSink` 구현 추가.
- [ ] **Step 7:** `capture.rs::open()`에 따라가기 호출 추가. 실패하는 무시 테스트 하나 추가: `crates/session/tests/loopback.rs`에 `#[ignore] desktop_source_thread_can_switch_desktop` — `DesktopSource::new(0, 60, 20_000)`를 만든 스레드에서 `desktop::follow_input_desktop()`이 `Ok`(창이 없어 `SetThreadDesktop`이 `ERROR_BUSY`로 실패하지 않음)인지.
- [ ] **Step 8:** `cargo test -p desktop -p input -p media -p session` → PASS; `cargo test -p session --test loopback -- --ignored desktop_source` → PASS (이 PC의 GPU로).
- [ ] **Step 9: Commit** `git add crates/desktop crates/input crates/media crates/session Cargo.lock && git commit -m "desktop, media, input: capture and injection follow the input desktop"`

---

### Task 3: 에이전트 모드 (`--agent`) — 머신 저장소, 파이프 서버, 승인 연결

**Files:**
- Create: `app/src/hostside.rs`, `app/src/agent/mod.rs`, `app/src/agent/datadir.rs`
- Modify: `app/Cargo.toml` (`control`, `desktop` 의존성; `windows` 기능 `Win32_Security_Authorization`, `Win32_Storage_FileSystem`), `app/src/main.rs` (역할 분기), `app/src/state.rs` (호스트 쪽을 `hostside`로 옮김), `app/src/logfile.rs` (`init(dir, file_name)`)

**Interfaces:**
- Consumes: `control::{ControlServer, HostCommand, HostStatus, TrustedView, SessionView, NetState, pipe_name}` (Task 1), `input::DesktopInjector` (Task 2), `hosts::{HostRegistry, remove_trusted}` (기존), `link::{host_listen, Approver, LinkConfig}`, `pairing::Store`.
- Produces:
  - `hostside.rs` (state.rs의 `admit_host_session`/`host_session`/`host_session_inner`와 신호 연결 재시도를 옮긴 것):
    - `pub struct HostSide { pub store: Arc<Mutex<Store>>, pub hosts: Arc<Mutex<HostRegistry>>, pub on_change: Arc<dyn Fn() + Send + Sync>, pub sas: bool }` (`Clone`)
    - `pub async fn connect_signal(report: impl Fn(NetState)) -> Arc<dyn Signal>` — 성공할 때까지 5초마다 재시도, 매번 `report(Offline(e))`, 성공 시 `report(Ready)`.
    - `pub async fn serve(side: HostSide, signal: Arc<dyn Signal>, approver: Arc<dyn link::Approver>, cfg: LinkConfig, code_rx: mpsc::UnboundedReceiver<()>)` — `host_listen` + 수락 루프. 세션 시작/끝에 `on_change()`. `host_session_inner`는 입력에 `DesktopInjector`를 쓴다(포터블에서도 같은 코드; 권한이 없으면 따라가기는 `Keep`).
    - `pub fn status_of(store: &Store, hosts: &HostRegistry, net: &NetState, sas: bool) -> HostStatus`.
  - `agent/datadir.rs`: `pub const DATA_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";` `pub fn machine_data_dir() -> (PathBuf, bool)` — `REMOTE_DATA_DIR`가 있으면 `(그 값, true)`, 아니면 `(%ProgramData%\Remote, false)`; `pub fn secure_dir(dir: &Path) -> io::Result<()>` — 폴더를 만들고 `DATA_SDDL` 적용(덮어쓰기 경로가 아닐 때만 호출).
  - `agent/mod.rs`: `pub fn run(stop_handle: Option<isize>) -> i32` — 순서: 데이터 폴더(+ACL) → `logfile::init(dir, "agent.log")` → `Store::open` → tokio 런타임 → `ControlServer::bind(pipe_name().0, console)`(`AddrInUse`면 "agent: already running" 로그 후 0 반환; `console` = `WTSGetActiveConsoleSessionId`를 `0xFFFFFFFF`면 `None`) → 신호 연결(`NetState`를 상태에 반영) → `hostside::serve`(승인 = `PipeApprover`) → `HostCommand` 처리 루프. `sas = sas::is_local_system()`(Task 6 전에는 `false` 고정).
  - `PipeApprover { server: Arc<ControlServer>, store }` — `link::Approver::approve`: `replaces = store.find_trusted(peer_id).is_some()` → `server.ask_approval(name, peer_id, replaces)`. 디버그 빌드에서 `REMOTE_AUTO_APPROVE=1`이면 바로 허용(포터블과 같은 규칙).
  - 명령 처리: `RegenerateCode` → identity 새 코드 + 저장 + `code_tx.send(())`; `RemoveTrusted(id)` → `hosts::remove_trusted`; `Disconnect(id)` → `hosts.stop(id)`. 처리 후와 `on_change` 때마다 `server.set_status(status_of(..))`.
  - 종료: `--stop-handle <n>`(서비스가 상속해 준 이벤트 핸들, 10진수)이 오면 그 핸들을 기다리는 스레드가 종료를 알림 → `hosts.close()` → 최대 1.5초 동안 세션이 `Bye`를 보내게 기다림 → 반환. 없으면(개발) 프로세스가 끝날 때까지 실행.
  - `main.rs`: `--service` → `service::run()` (Task 5 전에는 `--agent`·기본만), `--agent [--stop-handle n]` → `std::process::exit(agent::run(..))`, 그 밖 → 지금의 UI. 에이전트는 eframe을 만들지 않는다(창 없음).
  - `logfile::init(dir: &Path, file_name: &str)`; UI는 `"remote.log"`, 에이전트는 `"agent.log"`.

- [ ] **Step 1: 실패하는 테스트** — `hostside.rs`

```rust
#[test] fn status_lists_code_trusted_and_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path()).unwrap();
    s.add_trusted(sample_trusted("노트북")).unwrap();
    let mut h = HostRegistry::default();
    let _ = h.admit(Uuid::new_v4(), "거실 PC");
    let st = status_of(&s, &h, &NetState::Ready, false);
    assert_eq!(st.code, s.identity().code.display());
    assert_eq!(st.trusted.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["노트북"]);
    assert_eq!(st.sessions.len(), 1); assert_eq!(st.sessions[0].name, "거실 PC");
    assert_eq!((st.net, st.sas), (NetState::Ready, false));
}
```
  (`app`에 `tempfile` dev-dependency 추가.)
- [ ] **Step 2: 실패하는 테스트** — `agent/datadir.rs`

```rust
#[test] fn data_dir_override_skips_acl() { /* REMOTE_DATA_DIR 설정 시 (그 경로, true); 해제 시 경로가 ProgramData\Remote로 끝나고 false. env 테스트는 하나의 #[test] 안에서 순서대로 */ }
#[test] fn sddl_is_system_and_admins_only() { assert_eq!(DATA_SDDL, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"); assert!(!DATA_SDDL.contains(";BU)")); }
```
- [ ] **Step 3: 실패하는 테스트** — `agent/mod.rs`: 에이전트의 승인·명령 처리를 Signal 없이 확인하는 함수 단위 테스트

```rust
// fn apply(cmd: HostCommand, side: &HostSide, code_tx: &UnboundedSender<()>) 를 분리해 테스트
#[test] fn regenerate_saves_new_code_and_signals() { /* 이전 코드와 다름, identity.json 다시 열어도 새 코드, code_rx.try_recv() == Ok(()) */ }
#[test] fn remove_trusted_revokes_live_session() { /* hosts.rs 기존 테스트처럼: admit 후 RemoveTrusted → stop.reason() == Some(NotTrusted), store에서 사라짐 */ }
#[test] fn disconnect_stops_that_session_only() { /* 두 세션 중 하나 Disconnect → 그 stop만 cancelled */ }
#[tokio::test] async fn approver_with_no_ui_denies_fast() {
    // 실제 ControlServer(테스트용 파이프 이름) + PipeApprover, 클라이언트 없음
    let t = Instant::now();
    assert!(!approver.approve("노트북", Uuid::new_v4()).await);
    assert!(t.elapsed() < Duration::from_secs(1));
}
```
- [ ] **Step 4:** `cargo test -p app` → 실패 확인.
- [ ] **Step 5:** `hostside.rs`로 옮기기 + `state.rs`가 `hostside::connect_signal`/`serve`를 쓰도록 수정(포터블 동작은 그대로: `on_change`는 `AppEvent::HostsChanged` 전송, approver는 `UiApprover`). `logfile` 인자화. `agent` 모듈 구현, `main.rs` 분기.
- [ ] **Step 6:** `cargo test -p app` → PASS. `cargo build -p app` 경고 없음.
- [ ] **Step 7: 개발 스모크 (비관리자, 한 PC)** — 디버그 빌드로:
  1. `$env:REMOTE_DATA_DIR="D:\rt\agent"; $env:REMOTE_PIPE_NAME="\\.\pipe\remote-dev"; target\debug\remote.exe --agent` → `D:\rt\agent\agent.log`에 `host: listening`.
  2. 같은 명령을 한 번 더 → 두 번째는 `agent: already running` 로그 후 바로 끝남.
  3. 뷰어: 새 셸에서(`REMOTE_PIPE_NAME` 없이) `$env:REMOTE_DATA_DIR="D:\rt\viewer"; target\debug\remote.exe --connect <D:\rt\agent\identity.json의 코드>` → UI가 없으므로 뷰어에 즉시 "거부" 안내(60초 대기 없음), agent.log에 거부 기록.
  4. 에이전트를 `REMOTE_AUTO_APPROVE=1`로 다시 띄우고 3을 반복 → 접속되어 화면이 보이고 마우스가 움직임. 다음 `--connect-saved`는 승인 없이 접속.
- [ ] **Step 8: Commit** `git add app Cargo.lock && git commit -m "app: --agent host role with machine store, control pipe and pipe approvals"`

---

### Task 4: 앱 서비스 모드 (파이프 클라이언트)

**Files:**
- Create: `app/src/mode.rs`
- Modify: `app/src/state.rs`, `app/src/approve.rs`, `app/src/ui/home.rs`, `app/src/ui/mod.rs`, `app/src/main.rs`

**Interfaces:**
- Consumes: `control::{probe, PipeProbe, ControlClient, ClientMsg, ServerMsg, HostStatus, ApprovalPrompt, pipe_name}` (Task 1), `hostside` (Task 3).
- Produces:
  - `mode.rs`: `pub enum HostMode { Service, Portable }`; `pub fn choose_mode(probe: PipeProbe, service_installed: bool, dev_override: bool) -> HostMode` — 파이프가 있으면 `Service`; 없어도 서비스가 설치돼 있거나 `REMOTE_PIPE_NAME`이 설정돼 있으면 `Service`(에이전트를 기다림); 그 밖엔 `Portable`. `pub fn service_installed() -> bool` — `OpenSCManagerW(SC_MANAGER_CONNECT)` + `OpenServiceW("RemoteDesktopHost", SERVICE_QUERY_STATUS)` 성공 여부(비관리자도 가능).
  - `state.rs`: `enum HostLink { Local { hosts: Arc<Mutex<HostRegistry>>, code_changed: UnboundedSender<()> }, Service { tx: Option<ControlClient>, status: Option<HostStatus> } }`. 포터블은 지금과 같고(`Local`), 서비스 모드는 `net_main`이 `hostside::serve`를 부르지 않는다(뷰어용 신호 연결·온라인 확인은 그대로, 사용자 저장소 그대로).
  - `pub struct HostView { pub code: Option<String>, pub trusted: Vec<(Uuid, String)>, pub sessions: Vec<(u64, String)>, pub service: Option<ServiceState> }`, `pub enum ServiceState { Connecting, Connected }`; `AppState::host_view(&self) -> HostView` — 포터블은 저장소·레지스트리에서, 서비스는 마지막 `HostStatus`에서(연결 전이면 `code: None`).
  - `AppState::{regenerate_code, remove_trusted, disconnect_host}`는 모드에 따라 지금 동작 또는 `ClientMsg::{RegenerateCode, RemoveTrusted, Disconnect}` 전송. `host_sessions()`는 `host_view().sessions`로 대체.
  - 서비스 연결 작업 `service_link(tx: Sender<AppEvent>, ctx)`: `ControlClient::connect` 실패 시 1초마다 재시도. 새 `AppEvent`: `ServiceStatus(HostStatus)`, `ServiceDown`, `ServiceUp(ControlClient)`. `ServerMsg::Approval(p)` → 지금의 `AppEvent::Approval(ApprovalRequest{ name, peer_id, replaces: p.replaces, deadline: now + p.timeout_ms, reply })`; 작업이 `reply` 수신부를 들고 있다가 답을 `ClientMsg::Answer{approval, allow}`로 보냄. `ApprovalClosed{approval}` 또는 연결 끊김 → 그 수신부를 버린다 → 기존 `poll()`의 `retain(!reply.is_closed())`가 창을 닫는다. `VersionMismatch` → `net_error`와 같은 줄에 "원격 서비스와 버전이 다릅니다. 설치 파일을 다시 실행하세요" 표시하고 재시도 중지.
  - `poll()`의 `replaces` 채우기는 포터블일 때만(서비스는 에이전트가 계산해 옴).
  - UI(`home.rs`): `my_code`는 `host_view().code`(없으면 `—`, [복사]·[새로 만들기] 비활성); 배너·등록 기기 목록은 `HostView`에서. `service == Some(Connecting)`이면 회색 "원격 서비스에 연결하는 중…". 승인 창 코드는 그대로.

- [ ] **Step 1: 실패하는 테스트** — `mode.rs`

```rust
#[test] fn pipe_present_means_service_mode() { assert!(matches!(choose_mode(PipeProbe::Present, false, false), HostMode::Service)); }
#[test] fn installed_service_waits_for_agent_instead_of_hosting() { assert!(matches!(choose_mode(PipeProbe::Absent, true, false), HostMode::Service)); }
#[test] fn dev_pipe_override_waits_for_agent() { assert!(matches!(choose_mode(PipeProbe::Absent, false, true), HostMode::Service)); }
#[test] fn nothing_installed_is_portable() { assert!(matches!(choose_mode(PipeProbe::Absent, false, false), HostMode::Portable)); }
```
- [ ] **Step 2: 실패하는 테스트** — `state.rs`의 순수 부분: `fn host_view_from_status(s: Option<&HostStatus>, connected: bool) -> HostView`

```rust
#[test] fn view_before_first_status_has_no_code() { let v = host_view_from_status(None, false); assert_eq!(v.code, None); assert!(matches!(v.service, Some(ServiceState::Connecting))); }
#[test] fn view_mirrors_status() { /* code·trusted·sessions가 그대로 옮겨짐, service == Some(Connected) */ }
#[test] fn view_after_disconnect_keeps_nothing_stale() { /* 상태가 있었어도 connected=false면 code None, sessions 비움 (끊긴 동안 [끊기]가 엉뚱한 세션을 가리키지 않게) */ }
```
- [ ] **Step 3: 실패하는 통합 테스트** — `app` 테스트 모듈에서 실제 `ControlServer`(테스트 파이프 이름) + `service_link`:

```rust
#[tokio::test] async fn approval_dialog_closes_when_agent_goes_away() {
    // server.ask_approval 대기 중 → 앱 쪽 AppEvent::Approval 수신 → server drop
    // → 1초 안에 req.reply.is_closed() == true, 이어서 AppEvent::ServiceDown
}
#[tokio::test] async fn reconnects_after_agent_restart() { /* 서버 drop → ServiceDown → 같은 이름으로 다시 bind + set_status → 3초 안에 ServiceUp, ServiceStatus 수신 */ }
#[tokio::test] async fn answer_goes_back_over_the_pipe() { /* Approval 수신 → reply.send(true) → ask_approval == true */ }
```
- [ ] **Step 4:** `cargo test -p app` → 실패 확인.
- [ ] **Step 5:** `mode.rs`, `HostLink`, `service_link`, `host_view`, UI 변경 구현. `main.rs`가 시작 때 `choose_mode(probe(&name), service_installed(), dev)`를 계산해 `AppState::new`에 넘기고 `log!("ui: host mode {:?}")`.
- [ ] **Step 6:** `cargo test -p app` → PASS.
- [ ] **Step 7: 개발 스모크 (에이전트 + UI + 두 번째 UI 뷰어)**:
  1. Task 3 Step 7.1처럼 에이전트 실행(`REMOTE_AUTO_APPROVE` 없이).
  2. UI: `$env:REMOTE_DATA_DIR="D:\rt\ui"; $env:REMOTE_PIPE_NAME="\\.\pipe\remote-dev"; remote.exe` → remote.log에 `host mode Service`, 화면의 코드 = `D:\rt\agent\identity.json`의 코드.
  3. 뷰어(`REMOTE_DATA_DIR=D:\rt\viewer`, 파이프 변수 없음)에서 그 코드로 연결 → UI에 승인 창 → [허용] → 접속, UI 배너 "지금 '…'이(가) 이 컴퓨터에 접속 중" → [끊기]로 끊김.
  4. UI의 등록 기기 [삭제] → 뷰어의 다음 저장 연결이 "등록이 해제되었습니다".
  5. [새로 만들기] → 코드가 바뀌고 agent identity.json도 바뀜.
  6. 에이전트를 종료 → UI가 "원격 서비스에 연결하는 중…"; 다시 실행 → 코드가 다시 보임. 에이전트 없이 UI 먼저 실행해도 같은 표시(포터블 호스트를 띄우지 않음: remote.log에 `host: listening` 없음).
- [ ] **Step 8: Commit** `git add app && git commit -m "app: service mode drives the host side through the control pipe"`

---

### Task 5: 서비스 모드 (`--service`) — SCM과 에이전트 띄우기

**Files:**
- Create: `app/src/service/mod.rs`, `app/src/service/policy.rs`, `app/src/service/spawn.rs`
- Modify: `app/Cargo.toml` (`windows-service = "0.8"`; `windows` 기능 `Win32_System_RemoteDesktop`, `Win32_System_Environment`, `Win32_Security`), `app/src/main.rs`

**Interfaces:**
- Consumes: `agent::run`의 `--stop-handle` 규약 (Task 3).
- Produces:
  - `policy.rs` (순수, `Instant`는 인자로):
    - `pub const NO_SESSION: u32 = 0xFFFF_FFFF;` `pub fn console_session(raw: u32) -> Option<u32>` (`NO_SESSION` → `None`).
    - `pub struct Backoff` — `new()`, `fn next(&mut self, ran_for: Duration) -> Duration`: 1, 2, 4, 8, 16, 30, 30… 초; 직전 실행이 60초 이상이었으면 1초부터 다시.
    - `pub enum Cmd { Start(u32), Stop, None }`
    - `pub struct Supervisor` — `new()`; `fn on_console(&mut self, console: Option<u32>, now: Instant) -> Cmd` (세션 변경 알림 또는 주기 점검: 실행 중 세션 ≠ 콘솔 → `Stop`, 그 뒤 `on_exited`가 오면 새 세션으로 `Start`; 콘솔 없음 → 실행 중이면 그대로 두고 새로 띄우지 않음); `fn on_started(&mut self, session: u32, now: Instant)`; `fn on_exited(&mut self, now: Instant)` (재시작 시각 = now + backoff); `fn on_tick(&mut self, console: Option<u32>, now: Instant) -> Cmd` (예정 시각이 지났고 콘솔이 있으면 `Start(console)`); `fn on_stop_requested(&mut self) -> Cmd` (서비스 중지: 이후 아무것도 띄우지 않음).
  - `spawn.rs`: `pub struct Agent { pub process: HANDLE, pub stop_event: HANDLE, pub session: u32 }`; `pub fn start_agent(session: u32) -> windows::core::Result<Agent>` — 자기 토큰 `OpenProcessToken(TOKEN_DUPLICATE|TOKEN_QUERY|TOKEN_ASSIGN_PRIMARY|TOKEN_ADJUST_SESSIONID|TOKEN_ADJUST_DEFAULT)` → `DuplicateTokenEx(TokenPrimary)` → `SetTokenInformation(TokenSessionId, session)` → 상속 가능한 이름 없는 수동 리셋 이벤트 생성 → `CreateProcessAsUserW(token, exe, "\"<exe>\" --agent --stop-handle <n>", bInheritHandles = true, CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT, lpDesktop = "winsta0\\default")`. `pub fn stop_agent(a: Agent, grace: Duration)` — `SetEvent` → 최대 `grace`(5초) 대기 → 안 끝나면 `TerminateProcess`.
  - `mod.rs`: `pub fn run() -> i32` — `service_dispatcher::start("RemoteDesktopHost", ffi_service_main)`. 서비스 본체: 상태 `Running`, 받는 제어 `STOP | SHUTDOWN | SESSION_CHANGE`. 이벤트 루프(채널): SCM 제어, 에이전트 종료(대기 스레드가 `WaitForSingleObject(process)` 후 알림), 1초 틱. 모든 판단은 `Supervisor`, 실행은 `spawn`. 로그는 `agent::datadir::machine_data_dir()` 아래 `service.log`(`logfile::init(dir, "service.log")`; 폴더가 없으면 `secure_dir`로 만든다). 중지 → `stop_agent(5초)` → `Stopped`.

- [ ] **Step 1: 실패하는 테스트** — `policy.rs`

```rust
#[test] fn no_active_console_session() { assert_eq!(console_session(0xFFFF_FFFF), None); assert_eq!(console_session(1), Some(1)); }
#[test] fn backoff_grows_and_caps() {
    let mut b = Backoff::new(); let s = Duration::from_secs(1);
    let got: Vec<u64> = (0..7).map(|_| b.next(s).as_secs()).collect();
    assert_eq!(got, [1, 2, 4, 8, 16, 30, 30]);
}
#[test] fn backoff_resets_after_a_long_run() { let mut b = Backoff::new(); b.next(Duration::ZERO); b.next(Duration::ZERO); assert_eq!(b.next(Duration::from_secs(61)).as_secs(), 1); }
#[test] fn starts_in_console_session_at_boot() { let mut s = Supervisor::new(); assert_eq!(s.on_tick(Some(1), t0()), Cmd::Start(1)); }
#[test] fn session_switch_stops_then_starts_new() {
    let mut s = Supervisor::new(); s.on_started(1, t0());
    assert_eq!(s.on_console(Some(2), t0()), Cmd::Stop);
    s.on_exited(t0());
    assert_eq!(s.on_tick(Some(2), t0()), Cmd::Start(2)); // 세션 전환으로 끝난 것은 대기 없이
}
#[test] fn crash_restarts_with_backoff() {
    let mut s = Supervisor::new(); s.on_started(1, t0()); s.on_exited(t0() + ms(500));
    assert_eq!(s.on_tick(Some(1), t0() + ms(900)), Cmd::None);
    assert_eq!(s.on_tick(Some(1), t0() + ms(1600)), Cmd::Start(1));
}
#[test] fn no_console_session_waits() { let mut s = Supervisor::new(); assert_eq!(s.on_tick(None, t0()), Cmd::None); assert_eq!(s.on_console(None, t0()), Cmd::None); }
#[test] fn same_session_change_is_ignored() { let mut s = Supervisor::new(); s.on_started(1, t0()); assert_eq!(s.on_console(Some(1), t0()), Cmd::None); }
#[test] fn nothing_starts_after_stop_requested() { let mut s = Supervisor::new(); s.on_started(1, t0()); assert_eq!(s.on_stop_requested(), Cmd::Stop); s.on_exited(t0()); assert_eq!(s.on_tick(Some(1), t0() + Duration::from_secs(60)), Cmd::None); }
```
- [ ] **Step 2:** `cargo test -p app service::policy` → 실패 확인.
- [ ] **Step 3:** `policy.rs` 구현 → PASS.
- [ ] **Step 4:** `spawn.rs`, `mod.rs` 구현, `main.rs`의 `--service` 분기 연결. 비관리자 개발 셸에서 `remote.exe --service`를 직접 실행하면 디스패처가 `ERROR_FAILED_SERVICE_CONTROLLER_CONNECT`로 실패 → 로그 "service: must be started by the Service Control Manager" 후 종료 코드 1 (수동 확인).
- [ ] **Step 5:** `cargo test -p app` → PASS, `cargo build -p app --release` 성공.
- [ ] **Step 6: Commit** `git add app Cargo.lock && git commit -m "app: --service keeps one agent running in the console session"`

---

### Task 6: Ctrl+Alt+Del 끝까지

**Files:**
- Create: `app/src/sas.rs`
- Modify: `crates/proto/src/msg.rs`, `crates/session/src/{lib,host,viewer}.rs`, `crates/session/tests/loopback.rs`, `app/src/hostside.rs`, `app/src/agent/mod.rs`, `app/src/ui/session.rs`

**Interfaces:**
- Consumes: `hostside::HostSide.sas` (Task 3), `DesktopInjector` (Task 2).
- Produces:
  - `proto::Control`에 **끝에** 두 변형 추가(앞 변형 번호를 바꾸지 않게): `HostCaps { sas: bool }`, `SecureAttention`.
  - `session::InputSink`에 기본 구현 메서드: `fn supports_secure_attention(&self) -> bool { false }`, `fn secure_attention(&mut self) {}`.
  - `run_host`: 첫 `VideoConfig` 바로 뒤에 `Control::HostCaps { sas: sink.supports_secure_attention() }` 전송; `Control::SecureAttention` 수신 → `sink.secure_attention()`, 단 1초에 한 번까지(`pub const SAS_INTERVAL: Duration = Duration::from_secs(1)`).
  - `ViewerSession::host_caps(&self) -> Option<bool>` (받기 전 `None`), `ViewerSession::send_secure_attention(&self)`.
  - `app/src/sas.rs`: `pub fn is_local_system() -> bool` (프로세스 토큰 사용자 = `WinLocalSystemSid`); `pub fn send_sas() -> Result<(), String>` — `LoadLibraryW("sas.dll")` → `GetProcAddress("SendSAS")` → `extern "system" fn(BOOL)`로 `SendSAS(FALSE)` 호출(반환값 없음: 성공 여부는 수동 점검으로).
  - `hostside`의 싱크 래퍼 `HostSink { inj: DesktopInjector, sas: bool }` — `supports_secure_attention = sas`, `secure_attention` → `sas::send_sas()`(실패는 로그). 에이전트는 `sas = sas::is_local_system()`, 포터블은 `false`. 에이전트 `HostStatus.sas`도 같은 값.
  - UI: 위쪽 바에 `[Ctrl+Alt+Del]` 버튼(전체화면과 게임 모드 사이). `pub fn sas_button(caps: Option<bool>) -> (bool /*enabled*/, Option<&'static str> /*tooltip*/)` — `Some(true)` → `(true, None)`; 그 밖 → `(false, Some("상대 컴퓨터에 원격이 설치되어 있어야 보낼 수 있습니다"))`. 비활성 버튼은 `on_disabled_hover_text`로 툴팁.

- [ ] **Step 1: 실패하는 테스트**
  - `proto/src/msg.rs`의 `controls_roundtrip`에 `rt(Control::HostCaps { sas: true }); rt(Control::SecureAttention);` 추가, 그리고 `#[test] fn old_variant_numbers_unchanged() { assert_eq!(encode(&Control::Hello{device_id: Uuid::nil(), name: String::new()})[0], 0); assert_eq!(encode(&Control::Bye{reason: ByeReason::User})[0], 7); assert_eq!(encode(&Control::HostCaps{sas:false})[0], 8); assert_eq!(encode(&Control::SecureAttention)[0], 9); }`
  - `session/tests/loopback.rs`:
```rust
#[tokio::test] async fn host_caps_follow_sink_capability() { /* RecordingSink가 supports=true → viewer.host_caps() 가 1초 안에 Some(true); 기본 싱크 → Some(false) */ }
#[tokio::test] async fn secure_attention_reaches_sink_rate_limited() { /* send_secure_attention() 세 번 연속 → 싱크 카운터 1; 1.1초 뒤 한 번 더 → 2 */ }
```
  - `app/src/ui/session.rs`: `#[test] fn sas_button_states() { assert_eq!(sas_button(Some(true)), (true, None)); assert!(!sas_button(Some(false)).0); assert!(!sas_button(None).0); assert_eq!(sas_button(None).1, Some("상대 컴퓨터에 원격이 설치되어 있어야 보낼 수 있습니다")); }`
  - `app/src/sas.rs`: `#[test] fn dev_shell_is_not_system() { assert!(!is_local_system()); }`
- [ ] **Step 2:** `cargo test -p proto -p session -p app` → 실패 확인.
- [ ] **Step 3:** 구현.
- [ ] **Step 4:** `cargo test -p proto -p session -p app` → PASS.
- [ ] **Step 5: 개발 스모크:** Task 4 Step 7 구성에서 뷰어 위쪽 바의 [Ctrl+Alt+Del]이 비활성이고 마우스를 올리면 툴팁이 보인다(비관리자 에이전트는 SYSTEM이 아니므로). 포터블 호스트에 접속해도 같다.
- [ ] **Step 6: Commit** `git add crates/proto crates/session app && git commit -m "proto, session, app: Ctrl+Alt+Del from the viewer via SendSAS in the agent"`

---

### Task 7: 설치 파일 재작성 (머신 전체 설치 + 서비스 + 옮기기)

**Files:**
- Create: `installer/src/service.rs`, `installer/src/migrate.rs`, `installer/src/shell.rs`
- Modify: `installer/Cargo.toml` (`windows-service = "0.8"`; `windows` 기능 `Win32_Security`, `Win32_Security_Authorization`, `Win32_Storage_FileSystem`, `Win32_System_Ole`, `Win32_System_Variant`; dev `tempfile = "3"`), `installer/setup.exe.manifest` (`requireAdministrator`), `installer/src/{main,paths,sys}.rs`, `build-installer.ps1`(변경 없으면 그대로)

**Interfaces:**
- Consumes: 서비스 이름·인자 규약(Task 5: `"<exe>" --service`), UI `--autostart`(기존), 데이터 SDDL(Task 3의 `DATA_SDDL`과 같은 문자열을 `paths.rs`에 상수로 복제 — 설치기는 별도 워크스페이스).
- Produces:
  - `paths.rs`:
    - `pub const SERVICE_NAME: &str = "RemoteDesktopHost"; pub const SERVICE_DISPLAY: &str = "원격 호스트"; pub const DATA_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";`
    - `pub struct MachineLayout { pub dir /* %ProgramFiles%\Remote */, pub data_dir /* %ProgramData%\Remote */, pub start_menu_lnk /* %ProgramData%\Microsoft\Windows\Start Menu\Programs\원격.lnk */, pub desktop_lnk /* %PUBLIC%\Desktop\원격.lnk (FOLDERID_PublicDesktop) */ }` — `new(program_files, program_data, public_desktop)`, `app_exe()`, `uninstaller()`.
    - `pub struct UserLayout` = 지금의 `Layout`(이름만 변경: 옛 사용자별 설치 위치·`%APPDATA%\Remote`·사용자 바로 가기).
    - `pub fn service_command(exe: &Path) -> String` = `"\"<exe>\" --service"`; `autostart_command`는 그대로(HKLM Run에 씀).
    - `uninstall_entry(&MachineLayout, ..)` (HKLM에 씀; 문자열 모양은 지금과 같고 경로만 머신 위치).
  - `migrate.rs`:
    - `pub enum Migrated { Nothing, Copied(Vec<&'static str>) }`; `pub fn copy_host_data(user_data: &Path, machine_data: &Path) -> io::Result<Migrated>` — `machine_data/identity.json`이 이미 있으면 `Nothing`(절대 덮어쓰지 않음); `user_data/identity.json`이 없으면 `Nothing`; 아니면 `identity.json`과(있으면) `trusted.json`을 복사. `peers.json`·로그는 복사하지 않음(뷰어 쪽은 사용자 폴더에 그대로).
    - `pub fn remove_per_user_install(u: &UserLayout)` — 옛 실행 파일 종료(`sys::close_running(u.app_exe())`), HKCU `Run\Remote`·HKCU `Uninstall\Remote` 삭제, 사용자 시작 메뉴/바탕 화면 `원격.lnk` 삭제, `%LOCALAPPDATA%\Programs\Remote` 삭제. `%APPDATA%\Remote`는 지우지 않는다.
  - `service.rs`: `pub fn exists() -> bool`; `pub fn install_or_update(exe: &Path) -> Result<(), String>` — 없으면 `create_service(ServiceInfo{ name: SERVICE_NAME, display_name: SERVICE_DISPLAY, service_type: OWN_PROCESS, start_type: AutoStart, error_control: Normal, executable_path: exe, launch_arguments: ["--service"], account_name: None /* LocalSystem */ })`, 있으면 `change_config`로 같은 값; 둘 다 설명 `"로그인 화면과 관리자 권한 창에서도 이 컴퓨터를 원격으로 조작할 수 있게 합니다."`와 실패 동작 `restart 5초 ×3`, 초기화 주기 1일. `pub fn stop(timeout: Duration) -> Result<(), String>` (멈출 때까지 대기, 기본 15초); `pub fn start() -> Result<(), String>`; `pub fn delete() -> Result<(), String>`.
  - `shell.rs`: `pub fn launch_unelevated(exe: &Path, args: &str, workdir: &Path) -> Result<(), String>` — 관리자 설치기에서 UI를 관리자 권한 없이 띄우기: `IShellWindows::FindWindowSW(CSIDL_DESKTOP)` → `IShellBrowser` → `IShellView` → `IShellFolderViewDual` → `Application`(`IShellDispatch2`) → `ShellExecute(exe, args, workdir, "open", SW_SHOWNORMAL)`(탐색기 프로세스가 대신 실행 = 로그인한 사용자 권한).
  - `sys.rs`: `set_autostart`/`remove_autostart`/`register_uninstall`/`unregister_uninstall`이 HKLM을 쓰도록(사용자별 버전은 `migrate` 안의 HKCU 삭제 함수로 남김); `pub fn set_sas_policy()` = HKLM `SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System` `SoftwareSASGeneration` DWORD 3; `pub fn remove_sas_policy()` (값 삭제); `pub fn secure_dir(dir: &Path) -> Result<(), String>` (`DATA_SDDL` 적용, `SetFileSecurityW` DACL).
  - `main.rs` 흐름:
    - 설치(새로): 묻기 → `migrate::remove_per_user_install` → 파일 복사(`remote.exe`, 자신을 `uninstall.exe`) → `data_dir` 만들기 + `secure_dir` → `copy_host_data(%APPDATA%\Remote, data_dir)`(로그 남김) → `set_sas_policy` → `service::install_or_update` → `service::start` → HKLM Run(`--autostart`) → 공용 바로 가기 둘 → HKLM 앱 목록 → "지금 실행할까요?" → `shell::launch_unelevated(app_exe, "", dir)`.
    - 업데이트(`app_exe` 있음): 묻기 → `service::stop` → `close_running(app_exe)`(모든 세션의 UI·남은 에이전트) → 위와 같은 등록 갱신 → `service::start` → 이 사용자의 UI가 돌고 있었으면 `launch_unelevated(app_exe, "--autostart", dir)`. 다른 사용자 세션의 UI는 다음 로그인 때 HKLM Run으로 다시 뜬다(안내 문구에 적음).
    - 제거: 묻기 → 데이터도 지울지 한 번 묻기(`%ProgramData%\Remote`와 이 사용자의 `%APPDATA%\Remote`; 기본 [아니요]) → `service::stop` → `service::delete` → `close_running` → HKLM Run·바로 가기·앱 목록·`remove_sas_policy` 삭제 → (선택 시) 데이터 삭제 → 파일 삭제(`delete_dir_after_exit` 그대로).
    - `--silent`: 질문 없이 설치/업데이트(실행은 업데이트 때 원래 돌던 경우만), 제거는 데이터 유지.
  - 문구: 설치 질문 = `"원격을 이 컴퓨터에 설치할까요?\n\n· 설치 위치: {dir}\n· 컴퓨터가 켜지면 서비스로 자동 실행되어, 로그인 전 화면과 관리자 권한 창도 원격으로 조작할 수 있습니다.\n· 로그인하면 원격 창이 최소화된 채로 열립니다.\n· 시작 메뉴와 바탕 화면에 바로 가기를 만듭니다."`; 사용자별 설치가 있었으면 끝에 `"\n\n이전에 설치한 원격(사용자별 설치)은 지우고, 코드와 등록된 기기는 그대로 옮깁니다."`

- [ ] **Step 1: 실패하는 테스트** — `paths.rs`

```rust
#[test] fn machine_locations() {
    let l = MachineLayout::new(Path::new(r"C:\Program Files"), Path::new(r"C:\ProgramData"), Path::new(r"C:\Users\Public\Desktop"));
    assert_eq!(l.app_exe(), Path::new(r"C:\Program Files\Remote\remote.exe"));
    assert_eq!(l.uninstaller(), Path::new(r"C:\Program Files\Remote\uninstall.exe"));
    assert_eq!(l.data_dir, Path::new(r"C:\ProgramData\Remote"));
    assert_eq!(l.start_menu_lnk, Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\원격.lnk"));
    assert_eq!(l.desktop_lnk, Path::new(r"C:\Users\Public\Desktop\원격.lnk"));
}
#[test] fn service_command_quotes_path() { assert_eq!(service_command(Path::new(r"C:\Program Files\Remote\remote.exe")), r#""C:\Program Files\Remote\remote.exe" --service"#); }
#[test] fn uninstall_entry_uses_machine_uninstaller() { /* UninstallString == "\"C:\\Program Files\\Remote\\uninstall.exe\" --uninstall" */ }
// 기존 per_user_locations 테스트는 UserLayout 이름으로 유지
```
- [ ] **Step 2: 실패하는 테스트** — `migrate.rs` (tempdir)

```rust
#[test] fn copies_identity_and_trusted_when_machine_store_is_empty() {
    let (u, m) = (tempdir(), tempdir());
    write(u.path().join("identity.json"), "I"); write(u.path().join("trusted.json"), "T"); write(u.path().join("peers.json"), "P");
    assert_eq!(copy_host_data(u.path(), m.path()).unwrap(), Migrated::Copied(vec!["identity.json", "trusted.json"]));
    assert_eq!(read(m.path().join("identity.json")), "I"); assert_eq!(read(m.path().join("trusted.json")), "T");
    assert!(!m.path().join("peers.json").exists());
}
#[test] fn never_overwrites_existing_machine_identity() {
    let (u, m) = (tempdir(), tempdir());
    write(u.path().join("identity.json"), "USER"); write(m.path().join("identity.json"), "MACHINE");
    assert_eq!(copy_host_data(u.path(), m.path()).unwrap(), Migrated::Nothing);
    assert_eq!(read(m.path().join("identity.json")), "MACHINE");
}
#[test] fn nothing_to_copy_without_user_identity() { /* 사용자 폴더 비었거나 없음 → Nothing, 머신 폴더에 파일 없음 */ }
#[test] fn identity_without_trusted_copies_identity_only() { /* Copied(vec!["identity.json"]) */ }
```
- [ ] **Step 3:** `cargo test --manifest-path installer\Cargo.toml` → 실패 확인 (`target\release\remote.exe`가 없으면 먼저 `cargo build -p app --release`).
- [ ] **Step 4:** `paths.rs`, `migrate.rs` 구현 → 테스트 PASS.
- [ ] **Step 5:** `service.rs`, `shell.rs`, `sys.rs`, `main.rs`, 매니페스트 구현. 매니페스트 주석도 "requireAdministrator: 서비스 등록과 Program Files 설치에 필요"로.
- [ ] **Step 6:** `cargo test --manifest-path installer\Cargo.toml` → PASS; `.\build-installer.ps1` → `dist\RemoteSetup.exe` 생성. 개발 셸에서 실행하면 UAC 확인 창이 뜨는지만 확인하고 [아니요] (실제 설치는 Task 8 수동 점검표).
- [ ] **Step 7: Commit** `git add installer && git commit -m "installer: machine-wide install with the RemoteDesktopHost service and migration"`

---

### Task 8: 수동 점검표와 README

**Files:**
- Create: `docs/manual-tests/phase3-service.md`
- Modify: `README.md`

**Interfaces:**
- Consumes: Task 3~7의 동작과 로그 경로.
- Produces: 사용자가 관리자 PC에서 하나씩 체크하는 점검표, 갱신된 설치 안내.

- [ ] **Step 1:** 점검표 작성. 항목마다 "하는 일 / 기대 결과 / 볼 로그"(`%ProgramData%\Remote\service.log`, `agent.log`, `%APPDATA%\Remote\remote.log`). 최소 항목:
  1. 새 설치: UAC → 설치 → UI가 관리자 아닌 권한으로 뜨고 코드 표시(작업 관리자 "관리자 권한 있음" 열이 아니오). `sc qc RemoteDesktopHost` = AUTO_START, LocalSystem, `"…\remote.exe" --service`; `sc qfailure` = 5초 재시작 ×3. `%ProgramData%\Remote` 보안 탭에 SYSTEM·Administrators만.
  2. 사용자별 설치에서 업데이트: 이전 코드·등록 기기 유지, 다른 PC에서 저장 연결이 승인 없이 됨; `%LOCALAPPDATA%\Programs\Remote`·HKCU Run·사용자 바로 가기 없음.
  3. 재부팅 후 로그인하지 않은 상태에서 다른 PC가 저장 연결 → 로그인 화면이 보이고, 비밀번호 입력·로그인까지 원격으로 됨.
  4. 잠금(Win+L) 상태에서 접속 → 잠금 화면 → [Ctrl+Alt+Del] 버튼 → 보안 화면이 뜸 → 잠금 해제.
  5. 접속 중 UAC 창(예: 관리자 권한으로 메모장) → 원격 화면에 보안 데스크톱이 보이고 [예]를 클릭할 수 있음; 끝나면 일반 화면으로 이어짐 (agent.log에 데스크톱 전환 기록).
  6. 로그인 화면에서 모르는 기기가 코드로 접속 → 뷰어에 즉시 거부(60초 대기 없음).
  7. 로그인한 상태에서 코드 접속 → UI 승인 창 → 허용/거부/60초 무응답 = 거부.
  8. 빠른 사용자 전환(두 계정): 전환 뒤 에이전트가 새 세션에서 다시 뜸(service.log), 화면 앞 계정의 UI가 승인 창을 받음.
  9. 에이전트 강제 종료(작업 관리자) → 1초 안에 다시 뜸, UI는 "원격 서비스에 연결하는 중…" 뒤 복구; 연속 강제 종료 시 간격이 늘어남.
  10. `net stop RemoteDesktopHost` → 진행 중 세션의 뷰어에 "상대가 연결을 끝냈습니다" 류 안내, 5초 안에 서비스 멈춤.
  11. 업데이트 설치(같은 설치기 재실행) 중 접속이 끊겼다가 다시 연결 가능, UI 다시 뜸.
  12. 제거: 서비스·파일·바로 가기·앱 목록·HKLM Run·`SoftwareSASGeneration` 값 사라짐; 데이터 [아니요] → 재설치 시 같은 코드.
  13. 포터블(설치 안 한 PC에서 `remote.exe` 직접 실행): 지금처럼 동작, [Ctrl+Alt+Del] 비활성·툴팁.
  14. 지연: 게임 모드로 1단계와 체감 차이 없음(뷰어 구석 ms 값 비교).
  SendSAS가 에이전트에서 동작하지 않으면(4번 실패) 그 결과를 기록하라는 메모: 대안은 에이전트가 서비스에 요청해 서비스 프로세스가 `SendSAS`를 부르는 것.
- [ ] **Step 2:** README의 "설치" 절을 머신 전체 설치로 갱신: 관리자 권한 필요(UAC), 설치 위치 `%ProgramFiles%\Remote`, 서비스 "원격 호스트"로 부팅 시 자동 실행(로그인 전·잠금 화면·UAC 조작 가능), 로그인하면 창이 최소화된 채로 열림, 이전 사용자별 설치는 자동으로 정리되고 코드·등록 기기 유지, 제거 시 데이터(`%ProgramData%\Remote`, `%APPDATA%\Remote`) 지울지 물음, 자동 설치/제거 옵션 그대로, SmartScreen/Defender 예외 안내. "설치하지 않고 `remote.exe`만 실행하면 로그인 전 화면·Ctrl+Alt+Del은 안 됩니다" 한 줄. 개발 절에 `REMOTE_DATA_DIR`/`REMOTE_PIPE_NAME`으로 에이전트+UI를 비관리자로 돌리는 방법 세 줄.
- [ ] **Step 3:** `cargo test --workspace` 와 `cargo test --manifest-path installer\Cargo.toml` → 전부 PASS (무시 테스트 제외).
- [ ] **Step 4: Commit** `git add docs/manual-tests/phase3-service.md README.md && git commit -m "docs: phase 3 manual test checklist, machine-wide install README"`

---

## Self-Review

- **설계서 대응:** "설치 시 Windows 서비스로 등록, 부팅 시 자동 시작" → Task 5·7. "서비스가 현재 화면(로그인 화면 포함)에 맞춰 캡처/입력 도우미를 실행 → 잠금 화면·UAC 창도 조작" → Task 2(데스크톱 따라가기)·3(에이전트)·5(콘솔 세션 따라가기)·6(Ctrl+Alt+Del). "사용자 로그인 후 트레이 아이콘" → 범위 밖(지시대로), 대신 HKLM Run으로 UI 자동 실행(Task 7). "설치 파일 하나, 설치 → 바로 코드 표시, 제거 시 서비스도 제거" → Task 7(설치 후 UI 실행이 파이프로 코드 표시, 제거가 서비스 삭제). §8 역할 3개 → `--service`/`--agent`/기본. "승인은 첫 등록 때만, 60초 무응답 거부" → Task 1·3·4가 기존 규칙을 파이프로 옮김. "앞에 아무도 없으면 첫 등록 불가" → Task 1 `open(vec![]) == None`, Task 3 즉시 거부.
- **타입 일관성:** `HostStatus`/`ApprovalPrompt`/`ClientMsg`/`ServerMsg`/`HostCommand`는 Task 1에서 정의하고 Task 3·4가 같은 이름으로 씀. `HostSide { store, hosts, on_change, sas }`는 Task 3 정의, Task 6이 `sas`를 채움. `DesktopInjector`(Task 2) → `HostSink`(Task 6). `--stop-handle`(Task 3) ↔ `start_agent`(Task 5). `SERVICE_NAME`/`DATA_SDDL`은 app과 installer에 같은 문자열(설치기가 별도 워크스페이스라 복제; 두 곳 모두 테스트로 고정).
- **분량:** 코드 본문은 순수 알고리즘(백오프 수열, 라우팅 규칙)과 테스트 단언만; Win32 호출은 함수 이름과 인자만 정했다.
