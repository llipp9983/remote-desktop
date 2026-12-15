# 원격 프로그램 2단계(모니터 전환·파일 보내기·클립보드) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 접속 중인 세션에서 내 PC의 파일/폴더를 끌어다 놓기나 [파일 보내기] 버튼으로 상대 PC 바탕화면에 보내고, 복사·붙여넣기(Ctrl+C → 탐색기 Ctrl+V)로 파일과 텍스트를 양방향으로 옮긴다. 상대 PC에 모니터가 둘 이상이면 위쪽 바의 [모니터 1] [모니터 2]… 버튼으로 보는 모니터를 바꾼다.

**Architecture:** (모니터) 호스트가 모니터 목록을 새 제어 메시지 `Control::Monitors`로 알리고 뷰어가 `Control::SelectMonitor { name }`으로 고르면, 인코딩 스레드가 그 출력으로 캡처 파이프라인을 다시 만들고(새 `VideoConfig` + 키프레임) 입력 좌표 기준을 그 모니터 사각형으로 옮긴다 — 기존 `Resized` 경로를 그대로 탄다. (파일) 파일 바이트는 제어 스트림이 아니라 QUIC 양방향 스트림을 따로 열어 흐른다(첫 바이트 = 종류 태그 `Push`/`Fetch`/`Clip`, 우선순위를 영상·제어보다 낮춤). 두 쪽은 rmt/2에서만 보내는 새 제어 메시지 `Control::Features { bits }`로 기능을 알리고, 상대가 그 비트를 알린 뒤에만 스트림을 연다. 호스트에서 파일 저장·클립보드는 **항상 로그인한 사용자 계정의 프로세스**가 한다: 포터블이면 UI 프로세스 자신, 서비스 모드면 에이전트(SYSTEM)가 세션마다 띄우는 "사용자 도우미"(`remote.exe --user-helper`, 사용자 토큰)이고, 에이전트는 QUIC 스트림 ↔ 도우미 파이프를 바이트 그대로 펌프하고 클립보드 메시지만 메시지 단위로 중계한다. 클립보드 파일은 받는 쪽 클립보드에 가상 파일 데이터 개체(`CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS`/`IStream`)를 올려 두고, 탐색기가 붙여 넣을 때 그때 상대에게서 스트림으로 받아 온다(진행률·취소는 탐색기 복사 창).

**Tech Stack:** 기존(Rust stable MSVC, tokio, quinn 0.11 + rustls(ring), postcard+serde, `windows` 0.101 + `windows-core` 0.101(`implement`), eframe/egui 0.38). 새 크레이트 `crates/xfer`(전송 프로토콜·이름 안전·저장), `crates/clip`(Windows 클립보드·가상 파일). 새 외부 의존성 없음.

**Spec:** `docs/superpowers/specs/2026-12-14-remote-desktop-design.md` — 사용자 추가 요청("대상 컴퓨터의 모니터가 여러 개인 경우 상단 메뉴로 모니터 1, 모니터 2 등 버튼을 눌러 모니터 화면을 옮겨 다닐 수 있게") → Task 1. "### 파일"(끌어다 놓기·[파일 보내기]·복사/붙여넣기 양방향·끌어내기 없음·진행률/속도/취소·`(1)`·스트리밍)과 "화면·입력"의 "클립보드 텍스트 양방향 동기화". 1·3단계 계획(`2026-12-14-remote-phase1-core.md`, `2026-12-15-remote-phase3-service.md`)의 구조·이름을 그대로 쓴다.

**이 계획의 범위 밖:** 원격 화면에서 내 탐색기로 끌어내기(설계서가 제외), 이어받기(resume), 텍스트 외 서식(그림·RTF) 클립보드, 호스트 쪽 수신 알림 UI.

## 결정 사항 (이유와 함께; 구현자는 바꾸지 말 것)

1. **서비스 모드의 저장·클립보드 = 사용자 도우미 프로세스, 가장(impersonation) 아님.** 에이전트는 호스트 세션이 시작되면 `WTSQueryUserToken(콘솔 세션)` + `CreateProcessAsUserW`로 `remote.exe --user-helper <pipe>`를 사용자 계정으로 띄운다. 이유: (a) tokio 다중 스레드 런타임에서 `ImpersonateLoggedOnUser`는 스레드 단위라 작업이 스레드를 옮기면 SYSTEM으로 파일을 쓰는 사고가 난다; (b) 가상 파일 클립보드는 탐색기와 COM으로 직접 말하는데, SYSTEM 프로세스의 개체를 사용자 탐색기가 호출하려면 COM 접근 권한(DCOM 기본 ACL)을 풀어야 하고 UIPI도 걸린다 — 같은 사용자 프로세스면 보통의 OLE 클립보드다; (c) 도우미가 원격의 클립보드에서 복사된 파일을 읽을 때도 그 사용자 권한으로만 읽는다(SYSTEM이 임의 경로를 대신 읽지 않음); (d) 바탕화면 경로는 도우미 안에서 그냥 `SHGetKnownFolderPath(FOLDERID_Desktop)`, 파일 소유자도 자연히 사용자. 로그인한 사용자가 없으면(`WTSQueryUserToken`이 `ERROR_NO_TOKEN`) 도우미가 없고, 에이전트가 `Push` 스트림에 직접 `Reject(NoUser)`로 답한다 → 뷰어 문구 "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다". 에이전트 자신은 클립보드를 절대 만지지 않으므로 데스크톱 전환 스레드 규칙(`desktop::follow_input_desktop`을 부르는 스레드는 창을 갖지 않는다)과 충돌할 일이 없다. 도우미는 데스크톱을 바꾸지 않고 `winsta0\default`에 머문다(잠금 화면이 떠도 창 스테이션 클립보드는 그대로).
2. **스트림 종류와 기능 협상.** `Control::Features { bits: u32 }`를 `Control` 맨 끝(변형 번호 12; 10·11은 Task 1의 모니터 메시지)에 추가하고, 양쪽 모두 rmt/2 연결에서만 보낸다(뷰어: `Hello` 직후, 호스트: `HostCaps` 직후). rmt/2 옛 버전(3단계)은 못 읽는 제어 프레임을 건너뛰고, rmt/1에는 아예 안 보낸다. 상대의 `Features`가 오기 전/안 오면 그 기능의 스트림을 열지 않고 UI는 버튼을 끈다. HostCaps에 필드를 더하지 않는 이유: rmt/2 옛 뷰어가 `HostCaps` 해석에 실패하면 Ctrl+Alt+Del 버튼을 잃는다.
3. **취소 규칙 = "정상 종료(shutdown) 없이 버리면 취소".** quinn `SendStream`은 drop하면 암묵적으로 finish하므로, `xfer::quic::QuicSend` 래퍼가 `poll_shutdown` 없이 drop되면 `reset(CANCELLED)`을 부른다. `RecvStream` drop은 quinn이 `stop`한다. 파이프는 닫힘이 곧 취소. 그래서 전송 코드는 전송 수단과 무관하게 `BoxRead`/`BoxWrite`만 다루고, 받는 쪽은 "선언한 크기 전에 EOF" = 상대 취소로 보고 정리한다.
4. **받는 파일은 스테이징 후 이름 확정.** 바탕화면에 숨김 폴더 `~remote-<16hex>.partial`을 만들고 그 안에 모두 쓴 뒤, `End`를 받으면 최상위 항목마다 `MoveFileExW`(**`MOVEFILE_REPLACE_EXISTING` 없이**; `std::fs::rename`은 덮어쓰므로 금지)로 고유 이름(` (1)`, ` (2)`…)에 옮긴다. 실패·취소·끊김이면 스테이징 폴더를 통째로 지운다(`std::fs::remove_dir_all`은 정션/심볼릭 링크를 따라가지 않는다).
5. **클립보드 파일 = 지연 가상 파일.** 원격 → 내 PC: 호스트 쪽(도우미/포터블)이 클립보드의 `CF_HDROP` 변화를 보면 `ClipMsg::Files { offer, count }`만 보내고(경로·목록은 안 보냄), 뷰어는 즉시 로컬 클립보드에 가상 파일 개체를 올린다. 탐색기가 Ctrl+V로 `FILEGROUPDESCRIPTORW`를 처음 요청할 때 `Fetch` 스트림으로 목록을 받고, 파일마다 `FILECONTENTS`(`IStream`)를 읽을 때 `Fetch` 스트림 하나로 내용을 받는다. 내 PC → 원격은 같은 코드를 반대로 쓴다(호스트가 뷰어에게 `Fetch` 스트림을 연다). 대안(붙여넣기 시 `WM_RENDERFORMAT`에서 임시 폴더로 전부 받은 뒤 `CF_HDROP`)은 큰 파일에서 탐색기를 멈추게 하고 렌더 시간 제한에 걸려 버렸다. 진행률·속도·취소는 붙여 넣는 쪽 탐색기의 복사 창(`FD_PROGRESSUI`)이 보여 준다; 세션 창의 진행 패널은 끌어다 놓기/버튼 전송만 보인다.
6. **에코 방지 = 같은 프로세스가 바꾼 클립보드는 무시.** 감시 스레드는 `WM_CLIPBOARDUPDATE` 때 `GetWindowThreadProcessId(GetClipboardOwner())`가 자기 PID면 알리지 않는다(우리가 `SetClipboardData`/`OleSetClipboard`로 올린 것). 그래서 원격 → 로컬로 옮긴 내용이 다시 원격으로 돌아가지 않는다. 대가: UI 프로세스 안의 egui 텍스트 복사(코드 복사 등)는 원격에 동기화되지 않는다(문서에 적음).
7. **[파일 보내기] = 메뉴 버튼 두 항목 "파일…" / "폴더…".** `IFileOpenDialog`는 파일과 폴더를 한 창에서 같이 고를 수 없다. 파일: `FOS_ALLOWMULTISELECT|FOS_FORCEFILESYSTEM`, 폴더: 여기에 `FOS_PICKFOLDERS` 추가. 창은 별도 STA 스레드에서 띄운다(egui 스레드를 막으면 모든 창이 멈춘다); 전체화면이면 먼저 전체화면을 끝낸다.
8. **호스트 쪽 UI는 없음.** 받은 파일은 바탕화면에 바로 보이므로 원격 사용자에게 따로 알리지 않는다(로그만). 서비스 모드 UI까지 파이프로 알림을 끌고 오는 비용 대비 이득이 작다.
9. **뷰어는 보내기를 한 번에 하나씩**(나머지는 "대기 중"), 호스트는 세션당 동시에 받기 4개까지(넘으면 `Reject(Busy)`).
10. **모니터 전환.** (a) 목록은 `Control::Monitors { list, current }`(변형 번호 10), 선택은 `Control::SelectMonitor { name }`(11), `HostCaps`처럼 rmt/2에서만 보낸다; 옛 뷰어는 건너뛰고(버튼 없음), 옛 호스트는 목록을 안 보내므로 뷰어는 버튼을 안 그린다. 뷰어는 목록을 받은 뒤에만 `SelectMonitor`를 보낸다. (b) 모니터는 DXGI 번호가 아니라 **장치 이름**(`\\.\DISPLAY2`)으로 고른다: 꽂고 빼면 DXGI 순서가 바뀌기 때문. (c) 번호 매기기 = 데스크톱 좌표 왼쪽→오른쪽(같으면 위→아래) 순서로 "모니터 1..N", 주 모니터(좌표 (0,0)에서 시작)는 " (주)"를 붙인다. Windows 설정의 "1, 2" 번호는 DisplayConfig 대상 ID에 묶여 있어 DXGI에서 믿을 만하게 얻을 수 없다; 물리 배치 순서가 더 직관적이다. (d) 세션 시작 모니터 = 주 모니터(지금은 DXGI 0번이었음). (e) 같은 그래픽 카드의 출력이면 `Gpu`를 재사용하고 캡처·변환·인코더만 다시 만든다(전환 목표 0.5초 이내). (f) 꽂기/빼기·해상도 변경: 호스트 제어 루프가 2초마다 목록을 다시 읽어 바뀌었으면 `Monitors`를 다시 보낸다; 보고 있던 모니터가 사라지면 파이프라인 재구성이 주 모니터로 넘어가고 새 `current`를 알린다. (g) 게임 모드의 상대 이동(`MouseRel`)은 모니터와 무관하므로 그대로; 절대 좌표만 새 사각형에 맞춘다(`Resized`가 이미 `set_monitor`를 부른다).

## Global Constraints

- Windows 10/11 64비트. 툴체인 `stable-x86_64-pc-windows-msvc`. 파일은 LF.
- TLS/암호는 ring만. 새 크레이트·기능이 aws-lc-rs를 끌어오면 안 된다(`cargo tree -i aws-lc-rs`가 비어 있어야 함). `xfer`·`clip`의 quinn 의존은 `session`과 같은 `default-features = false, features = ["rustls-ring", "runtime-tokio"]`.
- 지연 최우선: 파일 바이트는 제어 스트림·영상 데이터그램에 절대 섞지 않는다. 파일 스트림 `SendStream::set_priority(FILE_STREAM_PRIORITY)`(= -10, 제어 스트림은 기본 0). 파일 처리 중 영상 경로에 잠금·복사를 더하지 않는다.
- `Control`에 새 변형은 맨 끝에만. 새 와이어 enum(`PushMsg`·`FetchMsg`·`ClipMsg`·`Refusal`·`StreamKind`)도 앞으로 추가는 맨 끝에만.
- 상대가 보낸 이름은 모두 신뢰하지 않는다: `xfer::safe_rel_path`를 통과한 것만 디스크·탐색기에 넘긴다(Task 3).
- 사용자에게 보이는 문구는 모두 한국어이며 이 계획에 적힌 문장을 그대로 쓴다.
- 디버그 훅(`REMOTE_DESKTOP_DIR` 저장 위치 바꾸기, `REMOTE_HELPER_SELF` 도우미를 자기 토큰으로 띄우기)은 `#[cfg(debug_assertions)]` 안에만.
- 개발 셸은 관리자가 아니다: SYSTEM·`WTSQueryUserToken` 경로는 주입(`REMOTE_HELPER_SELF=1`) + Task 10 수동 점검표로 확인. 클립보드 테스트는 실제 클립보드를 쓰므로 `clip` 테스트는 한 파일에서 전역 잠금으로 직렬화하고 `--test-threads=1`로 돈다.
- 파일은 역할별로 작게: 프로토콜(`xfer`), Win32 클립보드(`clip`), 앱 접착(`app/src/{userside,clipsync}.rs`, `app/src/helper/`), UI(`app/src/ui/{transfers,picker}.rs`).

## Review Focus

1. **큰 전송(수 GB, Wi-Fi) 중에도 화면·입력이 밀리지 않음** → 파일 스트림은 낮은 우선순위, 제어 메시지는 전송 중에도 바로 오간다. Task 4에 "푸시 중 Ping→Pong 지연" 테스트, Task 10에 체감 점검.
2. **바탕화면에 같은 이름(파일·확장자 없는 파일·폴더·이미 `(1)`이 있는 이름)이 있음** → 절대 덮어쓰지 않고 ` (1)`, ` (2)`…; 확정 순간 경쟁으로 이름이 생겨도 다음 번호. Task 3에 테스트.
3. **보내는 도중 취소(어느 쪽이든)·연결 끊김·디스크 가득** → 바탕화면에 반쪽 파일·`.partial` 폴더가 남지 않고, 뷰어 패널에 이유가 한국어로 보인다. Task 4에 테스트.
4. **클립보드 핑퐁** → 원격에서 받아 올린 텍스트/파일이 다시 원격으로 돌아가 서로 덮어쓰는 무한 반복이 없다. Task 7에 테스트(자기 프로세스가 올린 변경은 알리지 않음).
5. **옛 버전 상대(rmt/1, 3단계 rmt/2)** → 세션이 끊기지 않고, 모니터 버튼은 없고, [파일 보내기]는 꺼진 채 툴팁, 끌어다 놓으면 안내, 클립보드 메시지는 보내지 않는다. Task 1·2(세션)·Task 5(UI 상태)에 테스트.

(Review Focus 밖이지만 Task 1에 테스트로 고정: 보고 있던 모니터를 뽑으면 주 모니터로 넘어가고 버튼 목록이 갱신된다.)

---

## File Structure

```
crates/media/src/lib.rs           list_displays() -> Vec<DisplayInfo> (장치 이름·좌표·주 모니터)
crates/proto/src/msg.rs           Control::Monitors / SelectMonitor (맨 끝, Task 1)
crates/session/src/monitors.rs    새: MonitorInfo 순서·라벨(순수), 선택 제한
crates/session/src/host.rs        DesktopSource::select_display, HostOptions{monitors}, run_host_with
app/src/ui/session.rs             [모니터 N] 버튼 (Task 1), 파일 UI (Task 5)
crates/proto/src/xfer.rs          새: StreamKind, PushMsg, EntryHeader, Refusal, FetchMsg, ClipMsg, features 비트
crates/proto/src/msg.rs           Control::Features { bits } (맨 끝)
crates/session/src/streams.rs     새: Streams(열기·상대 기능), StreamHandler, 받기 루프(태그 읽기)
crates/session/src/{lib,host,viewer}.rs   Features 송수신, HostOptions/run_host_with, ViewerSession::start_with
crates/xfer/                      새 크레이트 (전송 수단 무관)
  src/lib.rs                      재내보내기, BoxRead/BoxWrite/Duplex, 상수
  src/safe.rs                     safe_rel_path, 금지 이름
  src/unique.rs                   unique_name, move_no_replace
  src/walk.rs                     plan_push용 로컬 트리 걷기(재분석 지점 안 따라감)
  src/staging.rs                  Staging(숨김 .partial 폴더, 확정, drop 시 삭제)
  src/wire.rs                     u32 LE 길이 + postcard 읽기/쓰기(상한 인자)
  src/progress.rs                 Progress, SpeedMeter, fmt_bytes
  src/push.rs                     send_push / receive_push / refuse_push
  src/fetch.rs                    serve_fetch / fetch_manifest / fetch_file (Task 9)
  src/quic.rs                     QuicSend(drop = reset), duplex_of(quinn 스트림)
  tests/push_quic.rs              실제 QUIC 링크 위 푸시·취소·지연
crates/clip/                      새 크레이트 (Windows 클립보드)
  src/lib.rs                      Clipboard 핸들, LocalClip, 오류
  src/thread.rs                   clip 스레드: OleInitialize, 메시지 전용 창, 감시, 명령 처리
  src/hdrop.rs                    CF_HDROP 읽기, 텍스트 읽기/쓰기
  src/vfile.rs                    가상 파일 IDataObject + IStream (Task 8)
  tests/clipboard.rs              실제 클립보드 왕복(직렬화)
app/src/userside.rs               새: UserSide — 호스트 쪽 받기·클립보드(포터블·도우미 공용)
app/src/clipsync.rs               새: ClipBridge — 로컬 클립보드 ↔ ClipMsg ↔ Fetch (양쪽 공용)
app/src/helper/mod.rs             새: --user-helper 진입점
app/src/helper/wire.rs            새: 도우미 파이프 메시지
app/src/helper/relay.rs           새: 에이전트 쪽 HelperSide(도우미 띄우기·펌프·중계)
app/src/service/spawn.rs          start_user_helper(사용자 토큰)
app/src/hostside.rs               HostSide.files: FilesMode, run_host_with에 핸들러
app/src/agent/mod.rs              FilesMode::Helper
app/src/state.rs                  ViewerSession::start_with, FilesMode::Local, 전역 Clipboard
app/src/ui/session.rs             끌어다 놓기 오버레이, [파일 보내기 ▾], 진행 패널
app/src/ui/transfers.rs           새: 전송 목록 모델(대기·진행·완료·실패), 표시 문구
app/src/ui/picker.rs              새: IFileOpenDialog (STA 스레드)
app/src/main.rs                   --user-helper 분기
docs/manual-tests/phase2-files.md 새: 수동 점검표
README.md                         파일·클립보드 안내
```

---

### Task 1: 여러 모니터 전환 (`media`, `proto`, `session`, 세션 창)

**Files:**
- Create: `crates/session/src/monitors.rs`, `crates/session/tests/monitors.rs`
- Modify: `crates/media/src/lib.rs`, `crates/proto/src/msg.rs`, `crates/session/src/{lib,host,viewer}.rs`, `app/src/hostside.rs`, `app/src/ui/session.rs`

**Interfaces:**
- Consumes: `media::desktop_outputs()`(DXGI 출력 목록, 지금의 `display_index` 순서), `Gpu::for_output`, `Capturer::new`, `DesktopSource`의 `Pipeline::build`/`rebuild`, `encode_loop`의 `SourceEvent::Resized` → `HostEvent::Resized { rect }` → `sink.set_monitor(rect)` + `VideoConfig` 경로, `sends_host_caps(protocol_version)`.
- Produces:
  - `media::DisplayInfo { pub index: u32 /* DXGI 순서 */, pub device: String /* \\.\DISPLAY2 */, pub x: i32, pub y: i32, pub width: u32, pub height: u32 }`; `pub fn list_displays() -> Result<Vec<DisplayInfo>, MediaError>`; `pub fn display_index_of(device: &str) -> Option<u32>`.
  - `proto::MonitorInfo { pub device: String, pub width: u32, pub height: u32, pub primary: bool }`; `Control::Monitors { list: Vec<MonitorInfo>, current: String }`(변형 10), `Control::SelectMonitor { device: String }`(변형 11). 목록은 이미 화면 순서(결정 10c)로 정렬돼서 온다.
  - `session::monitors`: `pub fn order(displays: &[media::DisplayInfo]) -> Vec<MonitorInfo>` — x 오름차순, 같으면 y; `primary` = `x == 0 && y == 0`. `pub fn label(list: &[MonitorInfo], i: usize) -> String` — `"모니터 {i+1}"`, 주 모니터면 `"모니터 {i+1} (주)"`. `pub const MONITOR_POLL: Duration = 2 s`, `pub const SELECT_INTERVAL: Duration = 300 ms`.
  - `FrameSource`에 기본 구현 메서드 추가: `fn select_display(&mut self, _device: &str) {}`(다음 `next`에서 그 출력으로 재구성해 `Resized`를 낸다), `fn current_display(&self) -> Option<String> { None }`.
  - `DesktopSource::new_primary(fps, kbps) -> Result<DesktopSource>` — 주 모니터(없으면 0번)로 시작; 내부 상태에 `device: String`. `select_display`는 같은 장치면 무시, 다르면 표시만 해 두고 `next`가 재구성(같은 어댑터 LUID면 `Gpu` 재사용, 결정 10e). 재구성에서 장치를 못 찾으면(뽑힘) 주 모니터로 넘어간다.
  - `HostEvent::Resized`에 `display: Option<String>` 추가(`source.current_display()`).
  - `HostOptions`(이 작업에서 새로 만든다): `#[derive(Default)] pub struct HostOptions { pub monitors: Option<Arc<dyn Fn() -> Vec<MonitorInfo> + Send + Sync>>, pub filter: Option<DatagramFilter> }`; `pub async fn run_host_with(link, source, sink, stop: impl Into<HostStop>, opts: HostOptions) -> Result<()>`. `run_host`/`run_host_filtered`는 이것을 부르는 얇은 래퍼(모니터 목록 없음).
  - 호스트 규칙: rmt/2이고 `opts.monitors`가 있으면 `HostCaps` 직후 `Monitors{list, current}`; 제어 루프에 `MONITOR_POLL` 틱 — `spawn_blocking(monitors)` 결과가 바뀌었으면 다시 보냄; `Resized`의 `display`가 바뀌면 다시 보냄. `SelectMonitor{device}`: 마지막으로 보낸 목록에 있고 `SELECT_INTERVAL`이 지났으면 `Shared.select: Mutex<Option<String>>`에 넣고 `want_key`; 없는 장치·너무 잦은 요청은 무시(로그 한 번). `encode_loop`가 매 바퀴 `select`를 꺼내 `source.select_display`.
  - 뷰어: `pub fn monitors(&self) -> Option<(Vec<MonitorInfo>, String)>`(받은 적 없으면 `None`); `pub fn select_monitor(&self, device: &str)` — 목록을 받았고 그 안에 있을 때만 보냄.
  - `hostside.rs`: `DesktopSource::new_primary(HOST_FPS, HOST_KBPS)`, `HostOptions { monitors: Some(Arc::new(|| media::list_displays().map(|d| session::monitors::order(&d)).unwrap_or_default())), .. }`로 `run_host_with`.
  - `ui/session.rs`: `pub fn monitor_buttons(m: Option<&(Vec<MonitorInfo>, String)>) -> Vec<(String /* 라벨 */, String /* device */, bool /* 지금 보는 중 */)>` — 목록이 2개 미만이거나 `None`이면 빈 목록. 위쪽 바 [전체화면] 다음에 `ui.selectable_label(지금, 라벨)`로 그리고 누르면 `select_monitor(device)`. 바 순서: [전체화면] [모니터 1 (주)] [모니터 2] … [Ctrl+Alt+Del] [게임 모드] [화질 ▾] [끊기]. 전환 중 화면은 새 프레임이 올 때까지 마지막 프레임 유지(기존 동작).

- [ ] **Step 1: 실패하는 테스트**

```rust
// proto msg.rs
#[test] fn monitor_variants_numbered() {
    assert_eq!(encode(&Control::Monitors { list: vec![], current: String::new() })[0], 10);
    assert_eq!(encode(&Control::SelectMonitor { device: String::new() })[0], 11);
    rt(Control::Monitors { list: vec![MonitorInfo { device: r"\\.\DISPLAY1".into(), width: 2560, height: 1440, primary: true }], current: r"\\.\DISPLAY1".into() });
}
// session monitors.rs
#[test] fn ordered_left_to_right_primary_marked() {
    // DISPLAY2 at (-1920,0) 1920x1080, DISPLAY1 at (0,0) 2560x1440, DISPLAY3 at (2560,-200)
    let m = order(&displays);
    assert_eq!(m.iter().map(|x| x.device.as_str()).collect::<Vec<_>>(), [r"\\.\DISPLAY2", r"\\.\DISPLAY1", r"\\.\DISPLAY3"]);
    assert_eq!(label(&m, 0), "모니터 1");
    assert_eq!(label(&m, 1), "모니터 2 (주)");
}
// app ui/session.rs
#[test] fn monitor_buttons_only_for_two_or_more() {
    assert!(monitor_buttons(None).is_empty());
    assert!(monitor_buttons(Some(&(vec![one_primary.clone()], one_primary.device.clone()))).is_empty());
    let b = monitor_buttons(Some(&(vec![left.clone(), primary.clone()], primary.device.clone())));
    assert_eq!(b, vec![("모니터 1".into(), left.device.clone(), false), ("모니터 2 (주)".into(), primary.device.clone(), true)]);
}
```

`crates/session/tests/monitors.rs` (GPU 없이: 두 "출력"을 흉내 내는 가짜 소스 — `select_display(d)` 뒤 다음 `next`에서 `Resized`(출력별 크기)와 `current_display`를 바꾸고, `desktop_rect`도 출력별로; 모니터 목록 클로저는 `Arc<Mutex<Vec<MonitorInfo>>>`를 읽음)

```rust
#[tokio::test] async fn viewer_gets_list_and_switch_moves_video_and_input() {
    // 목록 [A(1920x1080, 주), B(1280x1024)] → 2 s 안에 viewer.monitors() == Some((목록, A))
    // viewer.select_monitor(B) → 500 ms 안에 프레임 크기 1280x1024(VideoConfig), viewer.monitors().1 == B,
    // 기록 싱크의 set_monitor 마지막 값 == B의 rect; 이어서 보낸 MouseAbs 가 싱크에 도착
}
#[tokio::test] async fn unknown_or_rapid_selects_ignored() {
    // select_monitor("\\\\.\\DISPLAY9") → 아무 변화 없음(뷰어가 안 보냄); 원시 제어로 SelectMonitor{DISPLAY9} 보내도 호스트 무시
    // 100 ms 간격 A→B→A 원시 요청 → 재구성은 SELECT_INTERVAL 규칙대로 (가짜 소스의 select 호출 수 ≤ 2)
}
#[tokio::test] async fn list_change_is_pushed() {
    // tokio::time::pause 불가(QUIC) → 실제 2 s: 목록에서 B 제거 → MONITOR_POLL 안에 viewer.monitors() 목록 길이 1
}
#[tokio::test] async fn removed_monitor_falls_back_to_primary() {
    // B를 보는 중 가짜 소스가 B를 "잃으면" 주 모니터 A로 Resized → viewer.monitors().1 == A
}
#[tokio::test] async fn rmt1_viewer_gets_no_monitor_list() {
    // linked_pair_offering(&[ALPN_V1]) + 원시 rmt/1 뷰어(read_control 은 모르는 변형이면 Err): VideoConfig 다음에 오류 없이 Pong까지 읽힘
}
```

- [ ] **Step 2:** `cargo test -p proto`, `cargo test -p session --lib monitors`, `cargo test -p session --test monitors`, `cargo test -p app monitor` → 실패 확인.
- [ ] **Step 3:** 구현. `DesktopSource` 재구성은 지금의 `rebuild`(장치 분실 복구)와 같은 함수를 쓰되 대상 장치를 인자로 받게 한다.
- [ ] **Step 4:** 위 명령 + `cargo test -p session`(기존 loopback, GPU 테스트 포함) → PASS. `desktop_source_produces_keyframe`와 같은 GPU 테스트 하나 추가: `new_primary` 후 `select_display(지금 장치)`는 재구성하지 않는다(다음 `next`가 `Resized`가 아님).
- [ ] **Step 5: 손으로 확인** — 모니터 2개인 PC를 포터블 호스트로(`REMOTE_DATA_DIR` 둘): 바에 [모니터 1] [모니터 2 (주)] 같은 버튼, 지금 보는 쪽이 눌린 모양; 누르면 0.5초 안에 화면이 바뀌고 클릭 위치가 맞음; 게임 모드 시점 회전 그대로; 호스트 해상도 바꾸기 → 버튼 유지·화면 이어짐; 모니터 하나 뽑기 → 버튼 사라지고 남은 모니터 화면.
- [ ] **Step 6: Commit** `git add crates/media crates/proto crates/session app && git commit -m "session: switch between the host's monitors from the viewer's top bar"`

---

### Task 2: 와이어 타입, 기능 협상, 부가 스트림 (`proto`, `session`)

**Files:**
- Create: `crates/proto/src/xfer.rs`, `crates/session/src/streams.rs`, `crates/session/tests/streams.rs`
- Modify: `crates/proto/src/{msg,lib}.rs`, `crates/session/src/{lib,host,viewer}.rs`

**Interfaces:**
- Consumes: Task 1 `HostOptions`/`run_host_with`(필드 추가), `link::protocol_version(&conn)`, `link::testutil::{linked_pair, linked_pair_offering}`, 기존 `forward_controls`(못 읽는 프레임 건너뜀).
- Produces:
  - `proto::Control::Features { bits: u32 }` — 변형 번호 12 (Task 1의 `Monitors`=10, `SelectMonitor`=11 다음).
  - `proto::features::{PUSH: u32 = 1, CLIP_TEXT: u32 = 2, CLIP_FILES: u32 = 4, ALL: u32 = 7}`.
  - `#[repr(u8)] pub enum StreamKind { Push = 1, Fetch = 2, Clip = 3 }` + `fn from_tag(u8) -> Option<StreamKind>`, `fn tag(self) -> u8`, `fn required_feature(self) -> u32` (Push→PUSH, Clip→CLIP_TEXT, Fetch→CLIP_FILES).
  - `pub struct EntryHeader { pub path: String /* '/' 구분 상대 경로 */, pub dir: bool, pub size: u64, pub mtime_ms: i64 }`
  - `pub enum Refusal { NoUser, Busy, DiskFull, BadName, TooMany, SaveFailed }`
  - `pub enum PushMsg { Begin { entries: u32, total_bytes: u64 }, Accept, Reject(Refusal), Entry(EntryHeader), End, Done { saved: Vec<String> }, Failed(Refusal) }`
  - `pub enum FetchMsg { Manifest { offer: u64 }, File { offer: u64, index: u32 }, ManifestIs(Vec<EntryHeader>), FileIs { size: u64 }, Gone }`
  - `pub enum ClipMsg { Text(String), Files { offer: u64, count: u32 } }`
  - 모두 `Debug, Clone, PartialEq, Eq, Serialize, Deserialize`; `proto::lib`에서 재내보내기.
  - `session::FILE_STREAM_PRIORITY: i32 = -10`, `session::TAG_TIMEOUT: Duration = 5 s`, `session::STREAM_UNKNOWN: u32 = 1`(stop 코드).
  - `#[derive(Clone)] pub struct Streams` — `pub fn peer_features(&self) -> Option<u32>`; `pub async fn open(&self, kind: StreamKind) -> Result<(quinn::SendStream, quinn::RecvStream)>`: 상대 기능에 `kind.required_feature()`가 없으면 `SessionError::Protocol("상대가 지원하지 않는 기능")`; 있으면 `open_bi`, 우선순위 설정, 태그 1바이트 쓰기.
  - `pub trait StreamHandler: Send + Sync + 'static { fn on_stream(&self, kind: StreamKind, send: quinn::SendStream, recv: quinn::RecvStream, streams: Streams); }` — 받기 루프가 태그를 읽은 뒤 부른다(핸들러가 직접 spawn). 모르는 태그·`TAG_TIMEOUT` 초과 → `recv.stop(STREAM_UNKNOWN)`. 받은 쪽 `send`에도 우선순위 설정.
  - Task 1의 `HostOptions`에 필드 추가: `pub features: u32`, `pub handler: Option<Arc<dyn StreamHandler>>` (기본값 0 / 없음 = 지금까지와 같은 동작).
  - 호스트: rmt/2면 `HostCaps` 직후 `Features { bits: opts.features }`; `Hello`를 받은 뒤에만 받기 루프 시작(첫 양방향 스트림은 제어); 제어 루프에서 `Features` 수신 → `Streams`에 기록.
  - `ViewerSession::start_with(link: Link, features: u32, handler: Option<Arc<dyn StreamHandler>>) -> Result<ViewerSession>`; `start(link)` = `start_with(link, 0, None)`. rmt/2면 `Hello` 직후 `Features`. `pub fn streams(&self) -> Streams`, `pub fn peer_features(&self) -> Option<u32>`.

- [ ] **Step 1: 실패하는 테스트** — `proto` (msg.rs 테스트 모듈과 xfer.rs)

```rust
#[test] fn features_is_variant_12() {
    assert_eq!(encode(&Control::Features { bits: 7 })[0], 12);
    rt(Control::Features { bits: features::ALL });
}
#[test] fn stream_tags_fixed() {
    assert_eq!((StreamKind::Push.tag(), StreamKind::Fetch.tag(), StreamKind::Clip.tag()), (1, 2, 3));
    assert_eq!(StreamKind::from_tag(3), Some(StreamKind::Clip));
    assert_eq!(StreamKind::from_tag(0), None);
    assert_eq!(StreamKind::Fetch.required_feature(), features::CLIP_FILES);
}
#[test] fn xfer_msgs_roundtrip() { /* PushMsg 7개, FetchMsg 5개, ClipMsg 2개, Refusal 6개 모두 rt(); EntryHeader { path: "사진/a b.jpg", dir: false, size: u64::MAX, mtime_ms: -1 } 포함 */ }
```

- [ ] **Step 2:** `cargo test -p proto` → 컴파일 실패 확인.
- [ ] **Step 3:** `xfer.rs`·`Control::Features` 구현. `cargo test -p proto` → PASS.
- [ ] **Step 4: 실패하는 통합 테스트** — `crates/session/tests/streams.rs` (loopback.rs의 `FakeSource`/`RecordingSink` 같은 GPU 없는 소스를 이 파일에 작게 복제: 1x1 `Idle`만 내는 소스)

```rust
#[tokio::test] async fn features_exchanged_on_rmt2() {
    // host: run_host_with(features = ALL), viewer: start_with(features = PUSH)
    // 2 s 안에: viewer.peer_features() == Some(ALL); host 쪽 핸들러가 받은 Streams.peer_features() == Some(PUSH)
}
#[tokio::test] async fn no_features_on_rmt1() {
    // linked_pair_offering(&[ALPN_V1]): 세션은 정상(프레임 흐름), viewer.peer_features() == None (1 s 대기 후),
    // viewer.streams().open(StreamKind::Push) 는 Err
}
#[tokio::test] async fn handler_gets_kind_and_bytes() {
    // 기록용 핸들러(mpsc로 (kind, 읽은 바이트) 전달). viewer가 open(Push) → b"hi" 쓰고 finish
    // → 핸들러가 (Push, b"hi") 를 받음. 반대로 host 핸들러가 받은 Streams로 open(Fetch) → viewer 핸들러가 Fetch 받음
}
#[tokio::test] async fn unknown_tag_is_stopped() {
    // viewer.conn.open_bi() 로 직접 태그 0x7f 쓰기 → send.stopped().await == Ok(Some(STREAM_UNKNOWN.into())); 세션은 계속(Ping→Pong)
}
#[tokio::test] async fn open_refused_without_peer_feature() {
    // host features = CLIP_TEXT 만 → viewer.streams().open(StreamKind::Push) 는 Err, open(Clip) 은 Ok
}
#[tokio::test] async fn old_rmt2_host_skips_viewer_features() {
    // 원시 호스트(loopback.rs의 raw 방식: accept_bi → Hello 읽기) 가 Features 프레임을 받아도 forward_controls 경로가 계속 다음 메시지(Ping)를 읽는다
}
```

- [ ] **Step 5:** `cargo test -p session --test streams` → 실패 확인.
- [ ] **Step 6:** `streams.rs`, `HostOptions` 필드, `start_with` 구현. 받기 루프는 연결이 닫히면 끝나고, `AbortOnDrop`으로 세션과 함께 정리.
- [ ] **Step 7:** `cargo test -p session` → 전부 PASS(기존 loopback 포함; GPU 테스트는 기존대로).
- [ ] **Step 8: Commit** `git add crates/proto crates/session && git commit -m "session: feature negotiation and side streams for files/clipboard"`

---

### Task 3: 이름 안전성·고유 이름·스테이징 (`xfer` 1)

**Files:**
- Create: `crates/xfer/Cargo.toml`, `crates/xfer/src/{lib,safe,unique,walk,staging}.rs`

**Interfaces:**
- Consumes: `proto::EntryHeader`; `windows`(`Win32_Storage_FileSystem`, `Win32_Foundation`); `tempfile`(dev).
- Produces:
  - `pub struct Limits { pub max_entries: u32 /* 100_000 */, pub max_depth: usize /* 64 */, pub max_path_chars: usize /* 1024 */, pub reserve_bytes: u64 /* 64 MiB */, #[doc(hidden)] pub free_bytes_override: Option<u64> }` + `Default`.
  - `pub enum NameError { Empty, Absolute, DotDot, BadChar, Reserved, TrailingDotSpace, TooLong, TooDeep }` (`Display` 한국어 불필요, 로그용).
  - `pub fn safe_rel_path(wire: &str, limits: &Limits) -> Result<PathBuf, NameError>` — `'/'`로만 나눈다. 거부: 빈 문자열/빈 성분, `.`·`..`, `\`·`:`(드라이브·ADS 포함)·`<>"|?*`·제어문자(0x00–0x1F), 첫 문자 `/`(절대), 성분 끝 `.`/공백, 예약 이름(대소문자 무시, 확장자가 붙어도: `CON PRN AUX NUL COM1-9 LPT1-9 COM¹ COM² COM³ LPT¹ LPT² LPT³ CONIN$ CONOUT$`), 성분 255 UTF-16 초과, 전체 `max_path_chars` 초과, 깊이 `max_depth` 초과.
  - `pub fn unique_name(name: &str, attempt: u32) -> String` — 0이면 그대로; `"a.txt"`,1 → `"a (1).txt"`; `"archive.tar.gz"`,2 → `"archive.tar (2).gz"`; `"사진"`,1 → `"사진 (1)"`; `".gitignore"`,1 → `".gitignore (1)"`(점으로 시작하고 다른 점이 없으면 확장자 없음 취급).
  - `pub fn move_no_replace(from: &Path, to_dir: &Path, name: &str) -> io::Result<String>` — `attempt` 0부터 `MoveFileExW(from, to_dir\unique_name(name, attempt), MOVEFILE_COPY_ALLOWED 없음)`; `ERROR_ALREADY_EXISTS`/`ERROR_FILE_EXISTS`면 다음 번호(최대 10_000), 실제로 쓴 이름을 돌려준다.
  - `pub struct LocalEntry { pub header: EntryHeader, pub abs: PathBuf }`; `pub fn walk(roots: &[PathBuf], limits: &Limits) -> io::Result<Vec<LocalEntry>>` — 전위 순회(폴더가 그 내용보다 먼저, 같은 폴더 안은 이름순), 최상위 이름 = `file_name()`, 재분석 지점(심볼릭 링크·정션: `symlink_metadata().file_type().is_symlink()` 또는 `FILE_ATTRIBUTE_REPARSE_POINT`)은 건너뛰고 로그, `max_entries` 초과 시 `io::ErrorKind::Other("파일이 너무 많습니다 (최대 100,000개)")`. 최상위 이름이 둘 이상 같으면(다른 폴더의 같은 이름) 두 번째부터 `unique_name`으로 바꿔 선언.
  - `pub struct Staging` — `pub fn create(dest: &Path) -> io::Result<Staging>`: `dest\~remote-<16hex>.partial`을 새로 만들고(`create_dir`, 이미 있으면 다른 이름) 숨김 속성; `pub fn path(&self) -> &Path`; `pub fn finish(self, top_level: &[String]) -> io::Result<Vec<String>>` — 순서대로 `move_no_replace(staging\name, dest, name)`, 확정된 이름들을 돌려주고 빈 스테이징 폴더 삭제; `Drop`(finish 안 됨/실패) → `remove_dir_all`.

- [ ] **Step 1: 실패하는 테스트** (각 모듈 `#[cfg(test)]`)

```rust
#[test] fn rejects_unsafe_names() {
    let l = Limits::default();
    for bad in ["", "/a", "a//b", "..", "a/../b", "./a", "C:/x", "a:b", "a\\b", "a/b.", "a/b ", "CON", "con.txt",
                "x/LPT9.log", "COM¹", "nul.tar.gz", "a\u{1}b", "a|b", "a?b", "CONOUT$"] {
        assert!(safe_rel_path(bad, &l).is_err(), "{bad:?}");
    }
}
#[test] fn accepts_normal_names() {
    let l = Limits::default();
    assert_eq!(safe_rel_path("사진/여름 2026/a.jpg", &l).unwrap(), PathBuf::from("사진").join("여름 2026").join("a.jpg"));
    assert!(safe_rel_path("CONSOLE.txt", &l).is_ok());          // 예약 이름은 정확한 이름만
    assert!(safe_rel_path(".gitignore", &l).is_ok());
}
#[test] fn depth_and_length_limits() { /* 65단계 → TooDeep, 256자 성분 → TooLong, 64단계 OK */ }
#[test] fn unique_names() {
    assert_eq!(unique_name("a.txt", 0), "a.txt");
    assert_eq!(unique_name("a.txt", 1), "a (1).txt");
    assert_eq!(unique_name("archive.tar.gz", 2), "archive.tar (2).gz");
    assert_eq!(unique_name("사진", 1), "사진 (1)");
    assert_eq!(unique_name(".gitignore", 1), ".gitignore (1)");
    assert_eq!(unique_name("a (1).txt", 1), "a (1) (1).txt");
}
#[test] fn move_never_replaces() {
    // tempdir: dest/a.txt("old"), dest/a (1).txt("old1") 존재. src/a.txt("new") 를 move_no_replace → "a (2).txt",
    // dest/a.txt 내용은 여전히 "old". 폴더도 같은 규칙: dest/사진/ 존재 → "사진 (1)"
}
#[test] fn walk_preorder_skips_links() {
    // tempdir: root/f/{b.txt, a.txt, sub/c.txt}, root/f/link -> (정션은 mklink 불가하므로 std::os::windows::fs::symlink_dir 시도; 권한 없어 실패하면 그 부분만 건너뜀)
    // walk(&[root/f]) 경로 = ["f", "f/a.txt", "f/b.txt", "f/sub", "f/sub/c.txt"], dir/size 맞음
}
#[test] fn walk_renames_duplicate_roots() { /* x/a.txt 와 y/a.txt → 최상위 "a.txt", "a (1).txt" */ }
#[test] fn staging_dropped_is_removed() {
    // create(dest) → path 안에 파일 쓰기 → drop → dest 안에 아무것도 없음
}
#[test] fn staging_finish_moves_with_unique_names() {
    // dest/a.txt 존재. staging에 a.txt, 폴더 사진/b.txt → finish(["a.txt","사진"]) == ["a (1).txt","사진"], .partial 폴더 없음
}
```

- [ ] **Step 2:** `cargo test -p xfer` → 실패 확인.
- [ ] **Step 3:** 구현. 긴 경로는 `std::fs`가 자동으로 `\\?\`를 붙이므로 그대로 쓴다; `MoveFileExW`에는 `\\?\` 접두를 직접 붙여 넘긴다.
- [ ] **Step 4:** `cargo test -p xfer` → PASS.
- [ ] **Step 5: Commit** `git add crates/xfer Cargo.lock && git commit -m "xfer: safe names, unique naming, staging folder, local walk"`

---

### Task 4: 푸시 프로토콜과 진행률 (`xfer` 2)

**Files:**
- Create: `crates/xfer/src/{wire,progress,push,quic}.rs`, `crates/xfer/tests/push_quic.rs`
- Modify: `crates/xfer/Cargo.toml`(quinn, tokio, tokio-util), `crates/xfer/src/lib.rs`

**Interfaces:**
- Consumes: Task 3 전부; `proto::{PushMsg, EntryHeader, Refusal}`; dev: `link`(`testutil`), `session`(Ping 지연 테스트용).
- Produces:
  - `pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>; pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>; pub struct Duplex { pub send: BoxWrite, pub recv: BoxRead }`
  - `wire.rs`: `pub async fn write_msg<T: Serialize>(w: &mut BoxWrite, m: &T) -> io::Result<()>`, `pub async fn read_msg<T: DeserializeOwned>(r: &mut BoxRead, max: usize) -> io::Result<Option<T>>` (u32 LE + postcard; 깨끗한 EOF = `None`; 초과·해석 실패 = `InvalidData`). 상한: `MAX_MSG: usize = 64 * 1024`, `MAX_MANIFEST: usize = 16 * 1024 * 1024`, `MAX_TEXT: usize = 1024 * 1024`.
  - `progress.rs`: `#[derive(Default)] pub struct Progress { pub done: AtomicU64, pub total: AtomicU64 }`; `pub struct SpeedMeter` — `new()`, `fn sample(&mut self, now: Instant, done: u64) -> f64`(최근 1초 창의 바이트/초); `pub fn fmt_bytes(n: u64) -> String` (`"512 B"`, `"1.5 KB"`, `"12.3 MB"`, `"1.2 GB"`, 1024 단위).
  - `quic.rs`: `pub const CANCELLED: u32 = 0x43`; `pub fn duplex_of(send: quinn::SendStream, recv: quinn::RecvStream) -> Duplex` — `send`를 `QuicSend`로 감쌈: `poll_shutdown` = finish, shutdown 없이 drop = `reset(CANCELLED)`.
  - `push.rs`:
    - `pub enum PushError { Refused(Refusal), Cancelled, PeerCancelled, Read(String), Save(Refusal), Connection, Protocol }` — `Display`(그대로 UI 문구):
      - `Refused(NoUser)`: "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다"
      - `Refused(Busy)`: "상대 PC가 다른 파일을 받는 중입니다. 잠시 후 다시 보내세요"
      - `Refused(DiskFull)`/`Save(DiskFull)`: "상대 PC의 디스크 공간이 부족합니다"
      - `Refused(BadName)`/`Save(BadName)`: "받을 수 없는 이름의 파일이 있습니다"
      - `Refused(TooMany)`: "파일이 너무 많습니다 (최대 100,000개)"
      - `Refused(SaveFailed)`/`Save(SaveFailed)`: "상대 PC에서 파일을 저장하지 못했습니다"
      - `Cancelled`: "취소했습니다", `PeerCancelled`: "상대 PC에서 받기를 취소했습니다", `Read(name)`: "파일을 읽지 못했습니다: {name}", `Connection`: "연결이 끊어졌습니다", `Protocol`: "상대 PC와 주고받는 중 오류가 났습니다"
    - `pub struct PushPlan { pub entries: Vec<LocalEntry>, pub total_bytes: u64, pub label: String }`; `pub fn plan_push(roots: &[PathBuf], limits: &Limits) -> Result<PushPlan, PushError>` — `label` = 최상위가 하나면 그 이름, 여럿이면 `"{첫 이름} 외 {n-1}개"`.
    - `pub async fn send_push(plan: &PushPlan, d: Duplex, progress: &Progress, cancel: &CancellationToken) -> Result<Vec<String>, PushError>` — `Begin` → `Accept`/`Reject` 대기 → 항목마다 `Entry` + 파일이면 정확히 `size` 바이트(256 KiB 단위로 읽어 쓰기, `progress.done` 증가; 파일이 선언보다 짧으면 `Read(name)`) → `End` → `shutdown` → `Done{saved}`/`Failed(r)` 대기. 취소되면 `Duplex`를 그냥 버려 `Cancelled`.
    - `pub async fn receive_push(dest: &Path, d: Duplex, limits: &Limits, cancel: &CancellationToken) -> Result<Vec<String>, PushError>` — `Begin`: `entries > max_entries` → `Reject(TooMany)`; `total_bytes + reserve_bytes > 여유 공간`(`GetDiskFreeSpaceExW`, 테스트는 `free_bytes_override`) → `Reject(DiskFull)`; 아니면 `Staging::create` + `Accept`. `Entry`: `safe_rel_path` 실패 → `Failed(BadName)`; 부모가 최상위가 아니면서 앞서 선언된 폴더가 아니면 `Failed(BadName)`; 같은 경로 두 번 → `Failed(BadName)`; 폴더 `create_dir`, 파일 `OpenOptions::new().write(true).create_new(true)`로 정확히 `size` 바이트(EOF가 먼저 오면 `PeerCancelled`), `set_modified(mtime)`; 쓰기 `ERROR_DISK_FULL`/`StorageFull` → `Failed(DiskFull)`, 다른 쓰기 오류 → `Failed(SaveFailed)`. `End` → `Staging::finish(최상위 순서)` → `Done{saved}` → `shutdown`. 어떤 오류든 `Staging` drop으로 정리.
    - `pub async fn refuse_push(mut d: Duplex, r: Refusal)` — `Reject(r)` 쓰고 shutdown(Begin을 읽지 않아도 됨).

- [ ] **Step 1: 실패하는 단위 테스트** (`tokio::io::duplex` 두 쌍으로 `Duplex` 두 개를 엮는 `pair()` 도우미)

```rust
#[test] fn speed_over_one_second_window() { /* t0: 0, t0+0.5s: 5_000_000, t0+1.0s: 10_000_000 → ≈10 MB/s; t0+3s: 10_000_000 → 0 */ }
#[test] fn bytes_formatting() { assert_eq!(fmt_bytes(512), "512 B"); assert_eq!(fmt_bytes(1536), "1.5 KB"); assert_eq!(fmt_bytes(12_897_485), "12.3 MB"); }
#[tokio::test] async fn push_folder_and_files_roundtrip() {
    // src: 사진/{a.jpg(300 KiB 무작위), 빈폴더/}, memo.txt(0바이트); dest에 memo.txt 이미 있음
    // send_push == receive_push == ["사진", "memo (1).txt"], 내용·mtime(초 단위) 같음, dest에 .partial 없음,
    // progress.done == progress.total == total_bytes
}
#[tokio::test] async fn label_for_many() { /* plan_push([a.txt, b.txt, c]) .label == "a.txt 외 2개" */ }
#[tokio::test] async fn sender_cancel_leaves_nothing() {
    // 20 MiB 파일, progress.done > 1 MiB 되면 cancel → send_push == Err(Cancelled), receive_push == Err(PeerCancelled), dest 비어 있음
}
#[tokio::test] async fn receiver_cancel_reaches_sender() { /* 수신 쪽 cancel → receive_push Err(Cancelled), send_push Err(PeerCancelled 또는 Connection), dest 비어 있음 */ }
#[tokio::test] async fn disk_full_refused_up_front() { /* free_bytes_override = Some(1 MiB), 2 MiB 파일 → Err(Refused(DiskFull)) 문구 "상대 PC의 디스크 공간이 부족합니다" */ }
#[tokio::test] async fn hostile_entries_rejected() {
    // 손으로 쓴 송신: Begin → Accept 받음 → Entry{path:"../x"} → Failed(BadName), dest 비어 있음.
    // 같은 방식으로 "a/b.txt"(a 미선언), 같은 경로 두 번, "C:/x" 각각 BadName
}
#[tokio::test] async fn too_many_refused() { /* Begin{entries: 100_001} → Reject(TooMany) */ }
#[tokio::test] async fn refuse_push_message() { /* refuse_push(Refusal::NoUser) 상대의 send_push → Err(Refused(NoUser)), to_string() == "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다" */ }
```

- [ ] **Step 2:** `cargo test -p xfer --lib` → 실패 확인.
- [ ] **Step 3:** `wire`, `progress`, `push`, `quic` 구현. `cargo test -p xfer --lib` → PASS.
- [ ] **Step 4: 실패하는 QUIC 테스트** — `tests/push_quic.rs`

```rust
#[tokio::test] async fn push_over_quic_and_cancel_by_reset() {
    // linked_pair(): viewer.conn.open_bi() ↔ host.conn.accept_bi(), duplex_of 로 감싸 50 MiB 푸시 → 성공.
    // 두 번째 푸시: 5 MiB 지점에서 송신 cancel → 수신 쪽 Err(PeerCancelled), dest에 .partial 없음 (QuicSend drop = reset 확인)
}
#[tokio::test] async fn control_stays_fast_during_push() {
    // session::run_host_with + ViewerSession::start_with(기능 ALL) 위에서, 받는 핸들러 = receive_push(tempdir).
    // 200 MiB 푸시 동안 viewer.stats().rtt_ms 를 100 ms마다 읽어 최댓값 < 200.0
}
```

- [ ] **Step 5:** `cargo test -p xfer --test push_quic` → PASS (필요하면 `QuicSend` 수정).
- [ ] **Step 6:** `cargo tree -i aws-lc-rs` → 비어 있음.
- [ ] **Step 7: Commit** `git add crates/xfer Cargo.lock && git commit -m "xfer: push protocol with progress, cancel and disk checks"`

---

### Task 5: 포터블에서 끝까지 — 받기(`UserSide`)와 뷰어 보내기 UI

**Files:**
- Create: `app/src/userside.rs`, `app/src/ui/transfers.rs`, `app/src/ui/picker.rs`
- Modify: `app/src/hostside.rs`, `app/src/state.rs`, `app/src/ui/session.rs`, `app/src/ui/mod.rs`, `app/src/main.rs`, `app/Cargo.toml`(xfer; windows 기능 `Win32_UI_Shell`, `Win32_System_Com`)

**Interfaces:**
- Consumes: Task 1·2 `run_host_with`/`HostOptions`/`StreamHandler`/`Streams`/`start_with`; Task 4 `plan_push`/`send_push`/`receive_push`/`refuse_push`/`duplex_of`/`Progress`/`SpeedMeter`/`fmt_bytes`/`PushError`.
- Produces:
  - `userside.rs`: `pub fn desktop_dir() -> io::Result<PathBuf>` — 디버그 빌드에서 `REMOTE_DESKTOP_DIR`가 있으면 그것, 아니면 `SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None)`. `pub struct UserSide` — `pub fn new(dest: PathBuf) -> Arc<UserSide>`; `pub fn on_push(self: &Arc<Self>, d: Duplex)` — 세션당 `Semaphore(4)`, 자리가 없으면 `refuse_push(Busy)`, 있으면 spawn `receive_push` + 결과 로그(`host: received ["a.txt"] into <dest>` / `host: receive failed: …`). (Task 7·9에서 클립보드 메서드가 붙는다.)
  - `pub struct LocalHandler(pub Arc<UserSide>)` — `StreamHandler`: `Push` → `on_push(duplex_of(..))`, 그 밖 → 지금은 `recv.stop(STREAM_UNKNOWN)`.
  - `hostside.rs`: `pub enum FilesMode { Local, Helper }`, `HostSide`에 `pub files: FilesMode` 추가. `host_session_inner`가 `FilesMode::Local`이면 `desktop_dir()`(실패 시 로그 후 기능 0) → `HostOptions { features: features::PUSH, handler: Some(Arc::new(LocalHandler(UserSide::new(dir)))), .. }`로 `run_host_with`. 포터블(`state.rs`)은 `FilesMode::Local`, 에이전트는 Task 6 전까지 `FilesMode::Local`이 아닌 기능 0(`Helper`는 Task 6에서 구현; 그전엔 기능 0으로 둔다).
  - `state.rs`: `ViewerSession::start_with(link, features::PUSH, None)` (Task 7·9에서 값과 핸들러 바뀜).
  - `ui/transfers.rs` (순수, 테스트 대상):
    - `pub enum JobState { Waiting, Running, Done { saved: Vec<String> }, Failed(String), Cancelled }`
    - `pub struct Job { pub id: u64, pub label: String, pub state: JobState, pub progress: Arc<Progress>, pub cancel: CancellationToken, speed: SpeedMeter, pub ended_at: Option<Instant> }`
    - `pub struct Transfers` — `fn add(&mut self, label: String) -> (u64, Arc<Progress>, CancellationToken)`(첫 작업이면 `Running`, 아니면 `Waiting`); `fn next_waiting(&mut self) -> Option<u64>`(진행 중이 없을 때 대기 하나를 `Running`으로); `fn finish(&mut self, id: u64, r: Result<Vec<String>, PushError>)`(`Err(Cancelled)`→`Cancelled`); `fn cancel(&mut self, id: u64)`; `fn rows(&mut self, now: Instant) -> Vec<Row>`(완료·취소 행은 5초 뒤 사라짐, 실패 행은 [닫기]까지 남음); `fn dismiss(&mut self, id: u64)`.
    - `pub struct Row { pub id: u64, pub text: String, pub fraction: Option<f32>, pub can_cancel: bool, pub can_dismiss: bool }` — 문구:
      - 대기: `"대기 중: {label}"`
      - 진행: `"보내는 중: {label} — {pct}% · {fmt_bytes(speed)}/s"` (`fraction` = done/total, total 0이면 1.0)
      - 완료: `"보냄: {label} (상대 PC 바탕화면)"`
      - 취소: `"취소했습니다: {label}"`
      - 실패: `"보내지 못함: {label} — {오류 문구}"`
  - `ui/picker.rs`: `pub enum PickKind { Files, Folders }`; `pub fn pick_async(kind: PickKind, done: Box<dyn FnOnce(Vec<PathBuf>) + Send>)` — 새 스레드에서 `CoInitializeEx(COINIT_APARTMENTTHREADED)` → `IFileOpenDialog`(제목 파일: "상대 PC로 보낼 파일 선택", 폴더: "상대 PC로 보낼 폴더 선택"; 옵션은 결정 7) → `GetResults` → 경로들(취소면 빈 목록)로 `done`.
  - `ui/session.rs`:
    - `pub const UPDATE_NEEDED: &str = "상대 컴퓨터의 원격을 새 버전으로 업데이트해야 파일을 보낼 수 있습니다";`
    - `pub const DROP_HINT: &str = "여기에 놓으면 상대 PC 바탕화면으로 보냅니다";`
    - `pub fn send_enabled(peer_features: Option<u32>) -> (bool, Option<&'static str>)` — `PUSH` 비트가 있으면 `(true, None)`, 아니면 `(false, Some(UPDATE_NEEDED))`.
    - 위쪽 바: [전체화면] [모니터 N…](Task 1) [Ctrl+Alt+Del] **[파일 보내기 ▾]**(`ui.menu_button`; 항목 "파일…", "폴더…"; 열려 있으면 `menu_open = true`로 바 유지 — 화질 콤보와 같은 방식; 꺼졌으면 `on_disabled_hover_text(UPDATE_NEEDED)`) [게임 모드] [화질 ▾] [끊기].
    - 끌어다 놓기: `ui.input(|i| i.raw.hovered_files.is_empty())`가 아니면 반투명 검정 + 가운데 `DROP_HINT`(기능 없으면 `UPDATE_NEEDED`). `i.raw.dropped_files`의 `path`들 → 기능 있으면 `start_push(paths)`, 없으면 3초 안내 `UPDATE_NEEDED`. 게임 모드 중에는 무시.
    - `start_push(paths)`: `Transfers::add(label)` 후 tokio에서 `plan_push`(blocking 작업은 `spawn_blocking`) → `streams.open(Push)` → `send_push`; 끝나면 `finish` + `next_waiting` 시작 + 창 다시 그리기 요청. 진행 중에는 250 ms마다 다시 그림.
    - 진행 패널: 왼쪽 아래, 행마다 문구 + 진행 막대(`egui::ProgressBar`) + [취소]/[닫기]. 패널 위의 클릭은 원격으로 보내지 않는다(바와 같은 `over_bar` 규칙에 패널 사각형 추가).

- [ ] **Step 1: 실패하는 테스트**

```rust
// ui/transfers.rs
#[test] fn second_job_waits_then_runs() {
    let mut t = Transfers::default();
    let (a, ..) = t.add("a.txt".into()); let (b, ..) = t.add("사진".into());
    assert!(t.rows(Instant::now())[1].text.starts_with("대기 중: 사진"));
    t.finish(a, Ok(vec!["a.txt".into()]));
    assert_eq!(t.next_waiting(), Some(b));
}
#[test] fn running_row_text() {
    // progress total=200 MiB, done=100 MiB, 속도 샘플 12.3 MB/s → "보내는 중: a.txt — 50% · 12.3 MB/s", fraction 0.5, can_cancel
}
#[test] fn done_rows_fade_failed_rows_stay() {
    // finish(a, Ok) → 4 s 뒤 rows 에 "보냄: a.txt (상대 PC 바탕화면)", 6 s 뒤 없음.
    // finish(b, Err(PushError::Refused(Refusal::NoUser))) → 60 s 뒤에도 "보내지 못함: b — 상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다", can_dismiss; dismiss 후 없음
}
#[test] fn cancelled_row() { /* finish(a, Err(PushError::Cancelled)) → "취소했습니다: a.txt" */ }
// ui/session.rs
#[test] fn send_button_states() {
    assert_eq!(send_enabled(Some(features::ALL)), (true, None));
    assert_eq!(send_enabled(Some(features::CLIP_TEXT)), (false, Some(UPDATE_NEEDED)));
    assert_eq!(send_enabled(None), (false, Some(UPDATE_NEEDED)));
}
// userside.rs
#[tokio::test] async fn fifth_concurrent_push_is_busy() { /* 4개 수신을 멈춘 상태(송신이 Begin 뒤 멈춤)에서 다섯 번째 on_push → 상대 send_push Err(Refused(Busy)) */ }
```

- [ ] **Step 2:** `cargo test -p app` → 실패 확인.
- [ ] **Step 3:** 구현.
- [ ] **Step 4:** `cargo test -p app` → PASS.
- [ ] **Step 5: 손으로 확인 (포터블, 한 PC 두 데이터 폴더)** — 창 1: `$env:REMOTE_DATA_DIR="D:\rt\h"; $env:REMOTE_DESKTOP_DIR="D:\rt\desk"; cargo run -p app`, 창 2: `$env:REMOTE_DATA_DIR="D:\rt\v"; cargo run -p app -- --connect <창 1 코드>`. 탐색기에서 파일 3개+폴더 하나를 세션 창에 끌어다 놓기 → 오버레이 문구가 보이고, `D:\rt\desk`에 생기며, 두 번 하면 ` (1)`. [파일 보내기 ▾] → 폴더… 로 1 GB 폴더 → 진행률·속도가 움직이고 [취소] → `D:\rt\desk`에 `.partial` 없음.
- [ ] **Step 6: Commit** `git add app Cargo.lock && git commit -m "app: send files by drag and drop or picker; portable host saves to Desktop"`

---

### Task 6: 서비스 모드 — 사용자 도우미 프로세스와 중계

**Files:**
- Create: `app/src/helper/{mod,wire,relay}.rs`
- Modify: `app/src/service/spawn.rs`, `app/src/agent/mod.rs`, `app/src/hostside.rs`, `app/src/main.rs`, `app/Cargo.toml`(windows 기능 `Win32_System_Pipes` 필요 시), `crates/control/src/client.rs`(서버 SYSTEM 확인 함수 공개)

**Interfaces:**
- Consumes: `spawn::{launch, Launch, Job}`, `agent::console_session()`, `control::frame::{read_msg, write_msg}`, `control::client`의 서버 프로세스 SYSTEM 확인(공개: `pub fn pipe_server_is_local_system(pipe: &NamedPipeClient) -> io::Result<bool>`), Task 2 `StreamHandler`, Task 4 `duplex_of`/`refuse_push`, Task 5 `UserSide`/`desktop_dir`.
- Produces:
  - `spawn.rs`: `pub enum HelperSpawnError { NoUser, Failed(windows::core::Error) }`; `pub fn start_user_helper(session: u32, pipe: &str, job: &Job) -> Result<HANDLE, HelperSpawnError>` — `WTSQueryUserToken(session)`(`ERROR_NO_TOKEN` → `NoUser`) → `DuplicateTokenEx(TokenPrimary)` → 그 토큰의 환경 블록 → `launch(token, args = "--user-helper <pipe>", inherit = [], desktop = "winsta0\\default", job)`. 디버그 전용 `pub fn start_self_helper(pipe: &str, job: &Job) -> windows::core::Result<HANDLE>`(토큰 없이).
  - `helper/wire.rs` (모두 serde, postcard; `control::frame`으로 주고받음):
    - `pub enum HelperHello { Main, Stream { token: u64 }, Open { kind: u8 } }` — 도우미가 새 파이프 연결마다 처음 보냄.
    - `pub enum ToHelper { Clip(ClipMsg), Connect { token: u64, kind: u8 } }`, `pub enum FromHelper { Clip(ClipMsg) }` — `Main` 연결 위.
    - `Stream`/`Open` 연결은 hello 뒤로 바이트 그대로(QUIC 스트림의 태그 다음 바이트부터).
  - `helper/relay.rs` (에이전트 쪽):
    - `pub const HELPER_RETRY: Duration = 5 s;`
    - `pub struct HelperSide` — `pub fn start(conn_streams: Streams, rt: Handle) -> Arc<HelperSide>`: 파이프 이름 `\\.\pipe\remote-helper-<uuid>`, SDDL `D:P(A;;GA;;;SY)(A;;GRGW;;;<사용자 SID>)`(디버그 자기 모드는 현재 사용자 SID), `first_pipe_instance(true)`, `reject_remote_clients(true)`; 접속한 클라이언트의 `GetNamedPipeClientProcessId`가 띄운 도우미 PID가 아니면 끊음. 도우미가 없거나 죽으면 `HELPER_RETRY`마다 다시 띄우기(로그인 안 됨이면 조용히 재시도, 첫 실패 때만 로그 `host: no signed-in user; files and clipboard unavailable`). `pub fn shutdown(&self)` — 파이프 닫고 도우미 job 닫기(=종료).
    - `impl StreamHandler for HelperSide`: `Push`/`Fetch` → 도우미가 있으면 `token` 발급 → `Main`에 `Connect{token, kind}` → 도우미의 `Stream{token}` 연결과 짝지어(10 s 안에 안 오면 스트림 reset) `tokio::io::copy` 양방향 펌프; 한쪽이 오류·리셋이면 다른 쪽도 즉시 닫기(QUIC 쪽은 `QuicSend` drop = reset). 도우미가 없으면 `Push` → `refuse_push(NoUser)`, `Fetch` → `FetchMsg::Gone` 쓰고 shutdown. `Clip` → 메시지 단위 중계: QUIC 쪽 `ClipMsg`를 읽어 `Main`이 있으면 `ToHelper::Clip`으로, 없으면 버림; `FromHelper::Clip` → QUIC 쪽에 씀(클립 스트림이 없으면 버림).
    - 도우미의 `Open{kind}` 연결 → `streams.open(kind)`(상대 기능 없으면 파이프 닫기) → 펌프.
  - `helper/mod.rs`: `pub fn run(pipe: &str) -> i32` — 로그 파일 `%LOCALAPPDATA%\Remote\helper.log`, tokio 런타임, 파이프 연결(서버가 LocalSystem인지 확인; 디버그+`REMOTE_HELPER_SELF=1`이면 건너뜀) → `HelperHello::Main` → `UserSide::new(desktop_dir()?)`; `Connect{token, kind}` 받으면 새 연결 → `Stream{token}` → `Duplex`로 `UserSide::on_push`(Task 9에서 `on_fetch`). `Main`이 끊기면 종료(에이전트가 사라짐).
  - `hostside.rs`: `FilesMode::Helper` → 세션마다 `HelperSide::start`, `HostOptions { features: features::ALL /* Task 7·9 전까지는 PUSH */, handler: Some(side.clone()) }`, `run_host_with`가 끝나면 `side.shutdown()`.
  - `agent/mod.rs`: `HostSide { files: FilesMode::Helper, .. }`. `main.rs`: `--user-helper <pipe>` 분기 → `helper::run`.
  - 디버그 전용: `REMOTE_HELPER_SELF=1`이면 `start_self_helper`(관리자 아닌 개발 셸에서 에이전트+도우미 끝까지 확인).

- [ ] **Step 1: 실패하는 테스트** — `relay.rs` (파이프 대신 `tokio::io::duplex`로 "도우미 연결"을 흉내 내는 내부 함수 `pair_stream(token)`/`relay_clip(...)`를 대상으로; 실제 파이프 생성은 Step 5에서)

```rust
#[tokio::test] async fn connect_token_pairs_stream() { /* Connect{token:7} 발급 → Stream{token:7} 연결이 오면 두 쪽 바이트가 그대로 오감; 모르는 token 9 연결은 닫힘 */ }
#[tokio::test] async fn unpaired_stream_times_out() { /* tokio::time::pause, 10 s 지나도록 Stream 안 옴 → QUIC 쪽 대용 Duplex 가 끊김 */ }
#[tokio::test] async fn clip_messages_dropped_without_helper() { /* Main 없음: ClipMsg::Text("a") 버려짐; Main 연결 후 ClipMsg::Text("b") → ToHelper::Clip(Text("b")) */ }
#[tokio::test] async fn push_without_helper_is_refused_no_user() {
    // linked_pair 위 run_host_with(handler = 도우미 없는 HelperSide) → viewer send_push Err(Refused(NoUser)),
    // 문구 "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다"
}
#[test] fn helper_pipe_sddl() { assert_eq!(helper_sddl("S-1-5-21-1-2-3-1001"), "D:P(A;;GA;;;SY)(A;;GRGW;;;S-1-5-21-1-2-3-1001)"); }
```

- [ ] **Step 2:** `cargo test -p app helper` → 실패 확인.
- [ ] **Step 3:** 구현.
- [ ] **Step 4:** `cargo test -p app` → PASS.
- [ ] **Step 5: 손으로 확인 (관리자 아님)** — 3단계 README의 개발 방법대로 에이전트(`REMOTE_DATA_DIR=D:\rt\agent`, `REMOTE_PIPE_NAME=\\.\pipe\remote-dev`, `REMOTE_HELPER_SELF=1`, `REMOTE_DESKTOP_DIR=D:\rt\desk`) + 뷰어(다른 데이터 폴더, `--connect`) → 끌어다 놓기 → 작업 관리자에 `remote.exe --user-helper`가 보이고 `D:\rt\desk`에 저장. 도우미를 작업 관리자에서 끝내기 → 5초 안에 다시 뜨고 다음 전송이 됨. 세션 끊기 → 도우미 사라짐.
- [ ] **Step 6: Commit** `git add app crates/control && git commit -m "agent: per-session user helper receives files as the signed-in user"`

---

### Task 7: 클립보드 스레드와 텍스트 양방향 동기화 (`clip` 1, `clipsync`)

텍스트 동기화는 이 작업의 감시·중계 위에서 저절로 나온다(설계서 "클립보드 텍스트 양방향 동기화"를 여기서 끝냄).

**Files:**
- Create: `crates/clip/Cargo.toml`, `crates/clip/src/{lib,thread,hdrop}.rs`, `crates/clip/tests/clipboard.rs`, `app/src/clipsync.rs`
- Modify: `app/src/userside.rs`, `app/src/helper/{mod,relay}.rs`, `app/src/hostside.rs`, `app/src/state.rs`, `app/Cargo.toml`

**Interfaces:**
- Consumes: Task 2 `Streams`/`StreamKind::Clip`/`features`; Task 4 `wire::{read_msg, write_msg, MAX_TEXT}`, `duplex_of`; Task 6 `ToHelper::Clip`/`FromHelper::Clip`.
- Produces:
  - `clip` (`windows` 기능: `Win32_System_DataExchange`, `Win32_System_Ole`, `Win32_System_Com`, `Win32_System_Memory`, `Win32_UI_Shell`, `Win32_UI_WindowsAndMessaging`, `Win32_Foundation`, `Win32_System_Threading`):
    - `pub enum LocalClip { Text(String), Files(Vec<PathBuf>) }`
    - `#[derive(Clone)] pub struct Clipboard` — `pub fn start() -> Result<Clipboard, ClipError>`: 스레드 `"clip"`에서 `OleInitialize` → 메시지 전용 창(`HWND_MESSAGE`) → `AddClipboardFormatListener` → 메시지 루프. 명령은 채널 + `PostMessageW(WM_APP)`로 깨움. `pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<LocalClip>`; `pub fn set_text(&self, s: String)`(우리 창을 주인으로 `OpenClipboard(hwnd)` → `EmptyClipboard` → `CF_UNICODETEXT`); (Task 8에서 `set_virtual_files`).
    - 변경 알림 규칙: `WM_CLIPBOARDUPDATE` → 주인 창 PID가 자기 PID면 무시(결정 6) → `CF_HDROP`이 있으면 `Files`(`DragQueryFileW`), 아니고 `CF_UNICODETEXT`면 `Text`, 그 밖은 무시. `OpenClipboard` 실패(다른 프로그램이 잡고 있음)는 50 ms 간격 5번 재시도.
    - 이 스레드는 `desktop::follow_input_desktop`을 절대 부르지 않는다(창을 가진 스레드).
  - `app/src/clipsync.rs`:
    - `pub trait FetchOpener: Send + Sync + 'static { fn open_fetch(&self) -> BoxFuture<'static, io::Result<Duplex>>; }` — QUIC 쪽 구현 `QuicOpener(Streams)`(`open(Fetch)` + `duplex_of`), 도우미 쪽 구현은 파이프 `Open{kind: Fetch}`(Task 9에서 사용).
    - `pub struct ClipBridge` — `pub fn start(clip: Clipboard, to_peer: mpsc::Sender<ClipMsg>, from_peer: mpsc::Receiver<ClipMsg>, opener: Arc<dyn FetchOpener>, peer_features: u32) -> ClipBridge`: 로컬 `Text(s)` → `s.len() <= MAX_TEXT`이고 상대에 `CLIP_TEXT`면 `ClipMsg::Text(s)`(넘으면 로그만); 받은 `Text(s)` → `clip.set_text(s)`. (`Files`는 Task 9.) drop하면 작업 정리.
    - `pub fn clip_channels(d: Duplex) -> (mpsc::Sender<ClipMsg>, mpsc::Receiver<ClipMsg>)` — 프레임 ↔ 채널 어댑터(`read_msg(.., MAX_TEXT + 1024)`).
  - 연결:
    - 뷰어(`state.rs`): 앱 시작 때 `Clipboard::start()` 한 번(실패하면 로그, 클립보드 기능 없이). 세션 시작 후 `peer_features()`가 2초 안에 오고 `CLIP_TEXT`가 있으면 `streams.open(Clip)` → `clip_channels` → `ClipBridge::start`; 브리지는 `SessionWindow`가 들고 창과 함께 끝난다. 뷰어 기능 = `PUSH | CLIP_TEXT`.
    - 포터블 호스트: `LocalHandler`가 `Clip` 스트림을 받으면 `UserSide::attach_clip(d, opener)` → 같은 브리지(포터블 프로세스의 전역 `Clipboard`). 호스트 기능 = `PUSH | CLIP_TEXT`.
    - 도우미: `Main` 연결의 `ToHelper::Clip`/`FromHelper::Clip`을 채널로 바꿔 `UserSide::attach_clip`; 도우미 프로세스가 자기 `Clipboard::start()`. 에이전트 기능 = `PUSH | CLIP_TEXT`.

- [ ] **Step 1: 실패하는 테스트** — `crates/clip/tests/clipboard.rs` (전역 `static LOCK: Mutex<()>`; 다른 프로세스 역할은 `powershell -NoProfile -Command Set-Clipboard -Value ...`로)

```rust
#[test] fn other_process_text_is_reported() {
    // Clipboard::start → subscribe → powershell Set-Clipboard -Value "원격 테스트 123" → 3 s 안에 LocalClip::Text("원격 테스트 123")
}
#[test] fn own_set_text_is_not_reported() {
    // set_text("내가 올림") → 1 s 동안 아무 알림 없음; powershell Get-Clipboard == "내가 올림"
}
#[test] fn other_process_files_are_reported() {
    // tempdir 에 a.txt, b.txt → powershell Set-Clipboard -Path a.txt,b.txt → LocalClip::Files([a, b]) (순서 무관 비교)
}
```

`app/src/clipsync.rs` (가짜 클립보드 대신 실제 `Clipboard` 불필요한 부분만: 채널·크기 규칙을 순수 함수로 분리)

```rust
#[test] fn outgoing_text_rule() {
    assert_eq!(outgoing_text("a".into(), features::ALL), Some(ClipMsg::Text("a".into())));
    assert_eq!(outgoing_text("a".repeat(MAX_TEXT + 1), features::ALL), None);
    assert_eq!(outgoing_text("a".into(), features::PUSH), None);
}
#[tokio::test] async fn clip_channels_roundtrip() { /* 엮은 Duplex 두 개: 한쪽 Sender로 Text("가") → 다른 쪽 Receiver에서 Text("가"); 상대가 끊으면 Receiver None */ }
```

- [ ] **Step 2:** `cargo test -p clip -- --test-threads=1` 와 `cargo test -p app clipsync` → 실패 확인.
- [ ] **Step 3:** 구현.
- [ ] **Step 4:** 두 명령 → PASS.
- [ ] **Step 5: 손으로 확인** — Task 5 Step 5 구성(포터블 두 개)에서: 뷰어 쪽 메모장에서 글자 복사 → 세션 창 안 원격 메모장에서 Ctrl+V로 붙음; 반대로 원격에서 복사 → 로컬 메모장 Ctrl+V. 같은 글자가 계속 오가지 않음(두 로그에 같은 텍스트가 한 번씩만).
- [ ] **Step 6: Commit** `git add crates/clip app Cargo.lock && git commit -m "clip: clipboard watcher thread; sync clipboard text both ways"`

---

### Task 8: 가상 파일 데이터 개체 (`clip` 2)

**Files:**
- Create: `crates/clip/src/vfile.rs`
- Modify: `crates/clip/src/{lib,thread}.rs`, `crates/clip/Cargo.toml`(`windows-core` 0.101, `windows`의 `implement` 기능), `crates/clip/tests/clipboard.rs`

**Interfaces:**
- Consumes: `proto::EntryHeader`; `xfer::safe_rel_path`.
- Produces:
  - `pub trait FileSource: Send + Sync + 'static { fn manifest(&self) -> io::Result<Vec<EntryHeader>>; fn open(&self, index: u32) -> io::Result<Box<dyn Read + Send>>; }` — 둘 다 **블로킹**(clip 스레드나 탐색기 호출 스레드에서 불림; 구현은 네트워크를 기다려도 됨).
  - `impl Clipboard { pub fn set_virtual_files(&self, src: Arc<dyn FileSource>) }` — clip 스레드에서 `VirtualFiles` COM 개체를 만들어 `OleSetClipboard`(이후 `OleFlushClipboard`는 하지 않음: 지연이 핵심).
  - `vfile.rs`의 `#[implement(IDataObject, IDataObjectAsyncCapability)] struct VirtualFiles`:
    - 형식: `CFSTR_FILEDESCRIPTORW`(HGLOBAL), `CFSTR_FILECONTENTS`(ISTREAM, `lindex` = 항목 번호), `CFSTR_PREFERREDDROPEFFECT`(DROPEFFECT_COPY). `EnumFormatEtc`/`QueryGetData`는 이 셋만.
    - `FILEGROUPDESCRIPTORW`는 처음 요청 때 `src.manifest()`를 한 번 불러 캐시. 항목 경로마다 `safe_rel_path` 검사(실패 항목은 빼고 로그), `'/'`→`'\\'`, 259 UTF-16 넘는 경로는 빼고 로그. 플래그 `FD_ATTRIBUTES | FD_FILESIZE | FD_WRITESTIME | FD_PROGRESSUI | FD_UNICODE`, 폴더는 `FILE_ATTRIBUTE_DIRECTORY`. 크기 64비트(`nFileSizeHigh/Low`), 시각 `mtime_ms` → FILETIME. `manifest()` 실패 → `E_FAIL`.
    - `FILECONTENTS(lindex)` → `#[implement(IStream)] struct PullStream { reader: Box<dyn Read + Send>, size: u64, pos: u64 }`: `Read`는 리더에서 읽고(오류 → `E_FAIL`, 탐색기가 오류를 보임), `Stat`은 `cbSize = size`, `Seek`는 현재 위치 조회(0, CUR)만 성공·나머지 `STG_E_INVALIDFUNCTION`, 쓰기 계열은 `STG_E_ACCESSDENIED`. 폴더 항목의 `FILECONTENTS`는 `DV_E_LINDEX`.
    - `IDataObjectAsyncCapability`: `GetAsyncMode` = TRUE, `StartOperation`/`InOperation`/`EndOperation`은 상태만 기록(탐색기가 복사를 백그라운드 스레드에서 하게 함).
    - 붙여넣기 쪽에서 Explorer가 취소하면 `PullStream`이 해제되고 리더 drop → 전송 쪽에서 취소로 전파(Task 9).

- [ ] **Step 1: 실패하는 테스트** — `tests/clipboard.rs`에 추가 (같은 프로세스에서 `OleGetClipboard`로 다시 읽음; 다른 프로세스 검증은 `powershell Get-Clipboard -Format FileDropList`가 가상 파일을 못 읽으므로 Task 10 수동 점검)

```rust
struct Mem(Vec<(EntryHeader, Vec<u8>)>);   // FileSource: manifest = 헤더들, open(i) = Cursor
#[test] fn descriptor_lists_safe_entries_only() {
    // Mem: "사진"(dir), "사진/a.jpg"(5 bytes), "../evil.txt", "CON" → set_virtual_files
    // OleGetClipboard → GetData(FILEGROUPDESCRIPTORW): cItems == 2, 이름 "사진", "사진\\a.jpg", 플래그에 FD_PROGRESSUI, 크기 5
}
#[test] fn contents_stream_reads_bytes_and_size() {
    // 3 MiB 파일 하나 → GetData(FILECONTENTS, lindex 0) → IStream Stat.cbSize == 3 MiB, 끝까지 Read 한 바이트 == 원본
}
#[test] fn manifest_called_once() { /* AtomicUsize로 manifest 호출 수 세기: GetData 두 번 → 1 */ }
#[test] fn folder_has_no_contents() { /* lindex = 폴더 항목 → Err(DV_E_LINDEX) */ }
#[test] fn reader_error_becomes_e_fail() { /* open 이 Read 때 Err를 내는 리더 → IStream::Read 가 실패 */ }
```

- [ ] **Step 2:** `cargo test -p clip -- --test-threads=1` → 실패 확인.
- [ ] **Step 3:** 구현.
- [ ] **Step 4:** → PASS.
- [ ] **Step 5: Commit** `git add crates/clip Cargo.lock && git commit -m "clip: delayed virtual-file data object for Explorer paste"`

---

### Task 9: 클립보드 파일 양방향 — 가져오기 프로토콜과 연결

**Files:**
- Create: `crates/xfer/src/fetch.rs`
- Modify: `crates/xfer/src/lib.rs`, `app/src/clipsync.rs`, `app/src/userside.rs`, `app/src/helper/{mod,relay}.rs`, `app/src/hostside.rs`, `app/src/state.rs`

**Interfaces:**
- Consumes: Task 3 `walk`/`safe_rel_path`; Task 4 `wire`/`duplex_of`; Task 6 중계(`Fetch` 펌프, 도우미 `Open{kind}`); Task 7 `ClipBridge`/`FetchOpener`/`LocalClip::Files`; Task 8 `FileSource`/`set_virtual_files`.
- Produces:
  - `fetch.rs`:
    - `pub struct Offer { pub id: u64, roots: Vec<PathBuf>, walked: OnceLock<io::Result<Vec<LocalEntry>>> }` — `pub fn new(id: u64, roots: Vec<PathBuf>) -> Offer`; 목록은 처음 요청 때 `walk(roots)`(재분석 지점 안 따라감, `max_entries`).
    - `pub async fn serve_fetch(d: Duplex, current: impl Fn() -> Option<Arc<Offer>>)` — 요청 하나: `Manifest{offer}` → id가 현재 제안과 같으면 `ManifestIs(헤더들)`, 아니면 `Gone`; `File{offer, index}` → 같은 제안·범위 안·파일 항목이면 `FileIs{size}` + 정확히 `size` 바이트(파일이 짧아졌으면 그냥 끊음 = 상대 오류), 아니면 `Gone`. **목록에 있는 항목 말고는 어떤 경로도 열지 않는다.**
    - `pub async fn fetch_manifest(d: Duplex, offer: u64) -> io::Result<Vec<EntryHeader>>` (`Gone` → `ErrorKind::NotFound`; `read_msg(.., MAX_MANIFEST)`).
    - `pub async fn fetch_file(d: Duplex, offer: u64, index: u32) -> io::Result<(u64, BoxRead)>` — 크기와, 정확히 그만큼만 내주는 리더(일찍 EOF면 `UnexpectedEof`).
  - `clipsync.rs` 확장:
    - 로컬 `Files(paths)` → 상대에 `CLIP_FILES`면 `offer_id += 1`, `current = Some(Arc<Offer::new(id, paths)>)`, `ClipMsg::Files{offer: id, count: paths.len()}`. 로컬 `Text`가 오면 `current = None`(클립보드가 바뀌었으니 옛 제안 무효).
    - 받은 `Files{offer, ..}` → `clip.set_virtual_files(Arc<RemoteFiles>)`. `struct RemoteFiles { offer: u64, opener: Arc<dyn FetchOpener>, rt: Handle }`: `manifest()` = `rt.block_on(fetch_manifest(opener.open_fetch().await?, offer))`, `open(i)` = `rt.block_on(fetch_file(..))`의 리더를 `tokio_util::io::SyncIoBridge`로 감쌈(clip 스레드·탐색기 호출 스레드는 tokio 스레드가 아니므로 `block_on` 허용).
    - `pub fn serve(&self, d: Duplex)` — `serve_fetch(d, || current.clone())`를 spawn.
  - 연결: 뷰어 `start_with(link, features::ALL, Some(Arc::new(ViewerHandler(bridge 핸들))))` — `ViewerHandler`는 `Fetch`만 받아 `bridge.serve`, 나머지 stop(브리지는 클립 스트림이 열린 뒤 생기므로 `OnceLock`으로 나중에 채움; 그전 `Fetch`는 `Gone`). 포터블 `LocalHandler`·도우미의 `Fetch` → `UserSide::on_fetch(d)` → 같은 세션 브리지의 `serve`. 도우미의 `FetchOpener` = 새 파이프 연결 + `HelperHello::Open{kind: Fetch.tag()}`. 세 곳의 기능 값을 `features::ALL`로.

- [ ] **Step 1: 실패하는 테스트** (`fetch.rs`, 엮은 `Duplex` 쌍)

```rust
#[tokio::test] async fn manifest_then_file() {
    // tempdir: 사진/{a.jpg(1 MiB), b.jpg}, memo.txt → Offer::new(5, [사진, memo.txt])
    // fetch_manifest(.., 5) 경로 == ["사진", "사진/a.jpg", "사진/b.jpg", "memo.txt"]; fetch_file(.., 5, 1) 크기 1 MiB, 내용 같음
}
#[tokio::test] async fn stale_offer_is_gone() { /* 현재 제안 6 → fetch_manifest(.., 5) Err(NotFound); fetch_file(.., 6, 99) Err(NotFound); 폴더 index → Err(NotFound) */ }
#[tokio::test] async fn early_eof_is_error() { /* 서버가 FileIs{size: 10} 뒤 4바이트만 쓰고 끊음 → 리더 끝까지 읽기 Err(UnexpectedEof) */ }
#[tokio::test] async fn walk_does_not_follow_links() { /* symlink_dir 를 만들 수 있으면: 제안 안의 링크 폴더는 목록에 없음 */ }
```

`clipsync.rs`

```rust
#[test] fn local_text_invalidates_file_offer() { /* 순수 상태 OfferState: files([a]) → current Some(id 1); text → None; files([b]) → id 2 */ }
#[test] fn files_offer_needs_peer_feature() { /* peer_features = PUSH|CLIP_TEXT → Files 알림은 보내지 않음 */ }
```

- [ ] **Step 2:** `cargo test -p xfer fetch` 와 `cargo test -p app clipsync` → 실패 확인.
- [ ] **Step 3:** 구현.
- [ ] **Step 4:** `cargo test --workspace` → PASS (`clip`은 `cargo test -p clip -- --test-threads=1`로 따로).
- [ ] **Step 5: 손으로 확인 (포터블 두 개, Task 5 구성)** — 세션 창 안 원격 탐색기에서 폴더(하위 폴더+파일 여럿, 1 GB 파일 하나) 선택 → Ctrl+C → 내 탐색기 빈 폴더에서 Ctrl+V → 탐색기 복사 창(진행률·속도·취소)이 뜨고 구조 그대로 생김; 같은 이름이 있으면 탐색기가 묻는다. 복사 창에서 취소 → 반쪽 파일은 탐색기가 정리, 세션은 계속. 반대로 내 탐색기 Ctrl+C → 세션 창 안 원격 바탕화면 클릭 → Ctrl+V → 원격 화면에 복사 창이 뜨고 받아짐. 텍스트 복사 후 파일 Ctrl+V는 텍스트가 붙음(옛 제안 무효).
- [ ] **Step 6: Commit** `git add crates/xfer app && git commit -m "clipboard files both ways via delayed virtual files and fetch streams"`

---

### Task 10: 수동 점검표와 README

**Files:**
- Create: `docs/manual-tests/phase2-files.md`
- Modify: `README.md`

**Interfaces:**
- Consumes: Task 1~9의 동작·문구·로그(`%APPDATA%\Remote\remote.log`, `C:\ProgramData\Remote\agent.log`, `%LOCALAPPDATA%\Remote\helper.log`).
- Produces: 개발자가 아닌 사람이 하나씩 체크하는 한국어 점검표(3단계 점검표와 같은 형식: 용어 → 준비 → 항목마다 "하는 일 / 기대 결과 / 볼 로그", `[ ]` 체크), 갱신된 README.

- [ ] **Step 1:** 점검표 작성. 맨 앞에 "0. 모니터 전환" 절(모니터 2개 이상인 호스트 PC 필요): 0-1 버튼이 "모니터 1", "모니터 2 (주)"처럼 왼쪽→오른쪽 배치 순서로 보이고 지금 보는 버튼이 눌린 모양; 0-2 누르면 0.5초 안에 그 모니터 화면, 클릭 위치 정확; 0-3 게임 모드 시점 회전이 전환 뒤에도 됨; 0-4 해상도 변경·모니터 꽂기/뽑기 뒤 버튼이 2초 안에 바뀌고 보던 모니터를 뽑으면 주 모니터로; 0-5 모니터 하나인 PC·옛 버전 PC에는 버튼 없음; 0-6 서비스 설치 PC의 로그인 화면에서도 전환됨. 이어서 파일 항목, 최소:
  1. 끌어다 놓기: 파일 하나 → 오버레이 "여기에 놓으면 상대 PC 바탕화면으로 보냅니다" → 상대 바탕화면에 생김, 패널 "보냄: … (상대 PC 바탕화면)".
  2. 여러 파일+폴더(하위 폴더 포함) 끌어다 놓기 → 구조 그대로.
  3. 같은 이름 두 번 → `이름 (1).확장자`, 폴더는 `폴더 (1)`; 원래 파일 내용 그대로.
  4. [파일 보내기 ▾] → "파일…"(여러 개 선택) / "폴더…" 각각.
  5. 큰 파일(5 GB 이상) → 진행률·속도가 움직이고, 보내는 동안 마우스·화면이 평소처럼 부드러움(구석 ms 값 비교).
  6. 보내는 중 [취소] → "취소했습니다: …", 상대 바탕화면에 반쪽 파일·`~remote-….partial` 폴더 없음.
  7. 보내는 중 상대 PC 랜선/와이파이 끊기 → 뷰어 "연결이 끊어졌습니다", 상대 바탕화면에 흔적 없음.
  8. 상대 디스크보다 큰 파일 → "상대 PC의 디스크 공간이 부족합니다".
  9. 서비스 설치 PC, 로그인 화면(아무도 로그인 안 함)에서 파일 보내기 → "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다".
  10. 서비스 설치 PC, 일반 계정으로 로그인 → 받은 파일이 그 계정 바탕화면에 있고, 파일 속성 → 보안 → 고급의 소유자가 그 계정(SYSTEM 아님). 작업 관리자 "세부 정보"에서 `remote.exe`(사용자 이름 = 그 계정) 도우미가 접속 중에만 있음.
  11. 잠금 화면(Win+L) 상태에서 파일 보내기 → 잠긴 계정 바탕화면에 저장됨.
  12. 원격 → 내 PC 복사·붙여넣기: 원격 탐색기에서 파일/폴더 Ctrl+C → 내 탐색기 Ctrl+V → 탐색기 복사 창(진행률·속도·취소), 구조 그대로; 복사 창 취소 동작.
  13. 내 PC → 원격 복사·붙여넣기: 내 탐색기 Ctrl+C → 세션 창 안 원격 탐색기 Ctrl+V.
  14. 텍스트 양방향: 메모장끼리 양쪽 방향 복사·붙여넣기; 같은 내용이 계속 오가며 깜빡이지 않음.
  15. 옛 버전 상대(업데이트 안 한 PC): 세션은 정상, [파일 보내기]가 회색 + 툴팁 "상대 컴퓨터의 원격을 새 버전으로 업데이트해야 파일을 보낼 수 있습니다", 끌어다 놓으면 같은 안내, 클립보드는 동기화 안 됨.
  16. 사용자 바꾸기(빠른 사용자 전환) 뒤 다시 접속해 보내기 → 지금 화면 앞 계정의 바탕화면.
  알려진 한계 메모: 원격 화면에서 내 탐색기로 끌어내기는 지원하지 않음; 원격 창(UI) 안에서 복사한 글자는 동기화되지 않음; 경로가 260자를 넘는 파일은 복사·붙여넣기에서 빠짐(끌어다 놓기는 됨).
- [ ] **Step 2:** README 첫 목록에 줄 추가: 모니터 여러 개면 위쪽 바 [모니터 1] [모니터 2]…로 전환(주 모니터에 "(주)"), 파일 보내기(끌어다 놓기 / 위쪽 바 [파일 보내기 ▾] → 상대 바탕화면, 같은 이름이면 ` (1)`, 진행률·취소), 복사·붙여넣기(양방향, 파일과 텍스트), 원격 화면에서 끌어내기는 안 됨, 서비스 모드에서 로그인 전에는 받을 수 없음. "설치 후 확인 방법" 줄에 `docs/manual-tests/phase2-files.md` 추가. 개발 절에 `REMOTE_DESKTOP_DIR`, `REMOTE_HELPER_SELF=1`(디버그 빌드 전용) 두 줄.
- [ ] **Step 3:** `cargo test --workspace`, `cargo test -p clip -- --test-threads=1`, `cargo tree -i aws-lc-rs`(비어 있음) → 모두 기대대로.
- [ ] **Step 4: Commit** `git add docs/manual-tests/phase2-files.md README.md && git commit -m "docs: phase 2 file transfer manual checklist and README"`

---

## Self-Review

- **설계서·요청 대응:** 모니터 전환(추가 요청) → Task 1(결정 10). 끌어다 놓기 → 바탕화면: Task 5(UI·포터블), Task 6(서비스 모드). [파일 보내기] + Windows 파일 선택 창(파일/폴더): Task 5(결정 7). 원격 → 내 PC Ctrl+C/Ctrl+V: Task 7(감시)·8(가상 파일)·9(가져오기). 반대 방향: Task 9(같은 코드, 호스트가 `Fetch`를 엶). 끌어내기 없음: 범위 밖에 명시, 점검표 한계 메모. 진행률·속도·취소: 푸시는 Task 4(`Progress`/`SpeedMeter`/취소)·Task 5(패널), 붙여넣기는 탐색기 복사 창(결정 5). 같은 이름 ` (1)`: Task 3(`unique_name`/`move_no_replace`). 큰 파일 스트리밍: Task 4(256 KiB 단위, 50·200 MiB QUIC 테스트), Task 8(`IStream` 지연 읽기, 64비트 크기). 클립보드 텍스트 양방향: Task 7. 이미 인증된 세션 안에서만, 새 승인 없음: 스트림은 세션 연결 위에서만 열림(Task 2).
- **강제 결정점:** (1) SYSTEM 에이전트 저장 위치·소유자 → 결정 1·Task 6(도우미), 로그인 없음 거절 문구 → Task 4 `Refusal::NoUser`·Task 6 테스트. (2) 경로 안전 → Task 3·Task 4 `hostile_entries_rejected`·Task 8 서술자 검사·Task 9 "목록 밖 경로 안 엶". (3) 가상 파일 클립보드·에코·데스크톱 전환 → 결정 5·6, Task 7·8. (4) 프로토콜(요청/수락, 항목 헤더, 스트림 흐름 제어, 양쪽 취소, 진행) → Task 4. (5) UI → Task 5, 호스트 UI 없음 → 결정 8. (6) 옛 버전 → 결정 2·10a, Task 1·2·5 테스트.
- **타입 일관성:** `MonitorInfo`/`Control::{Monitors, SelectMonitor}`/`HostOptions{monitors, filter}`/`run_host_with`(Task 1) → Task 2가 `HostOptions`에 `features`/`handler`를 더함 → Task 5·6이 채움. 제어 변형 번호: `Monitors`=10, `SelectMonitor`=11(Task 1), `Features`=12(Task 2). `StreamKind`/`PushMsg`/`FetchMsg`/`ClipMsg`/`Refusal`/`EntryHeader`/`features`(Task 2) → Task 4·6·7·9. `Duplex`/`BoxRead`/`BoxWrite`/`duplex_of`(Task 4) → Task 5·6·7·9. `Streams`/`StreamHandler`/`start_with`(Task 2) → Task 4 테스트·5·6·7·9. `UserSide::{new, on_push}`(Task 5), `attach_clip`(Task 7), `on_fetch`(Task 9); `FilesMode::{Local, Helper}`(Task 5·6); `HelperHello`/`ToHelper`/`FromHelper`(Task 6) → Task 7·9. `FileSource`(Task 8) ↔ `RemoteFiles`(Task 9). `LocalEntry`/`walk`(Task 3) → Task 4 `PushPlan`, Task 9 `Offer`.
- **기능 값의 단계별 변화:** Task 5 `PUSH` → Task 7 `PUSH|CLIP_TEXT` → Task 9 `ALL`(뷰어·포터블 호스트·에이전트 모두). 각 작업이 켜기 전에 그 기능을 받을 코드가 있다. 모니터 목록은 기능 비트와 무관(rmt/2면 항상).
- **분량:** 코드 본문은 테스트 단언과 시그니처·문구만; Win32 호출은 이름과 플래그만 정했다.
