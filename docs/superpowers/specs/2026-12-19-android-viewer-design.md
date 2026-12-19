# ONVIA 안드로이드 앱 (원격 보기 전용) 설계

2026-12-19. 사용자 승인: "진행" (아래 1~4절이 그때 제시한 설계).

## 1. 무엇을, 왜

안드로이드폰으로 자기 PC(집 Desktop-BUUB5, 서버컴 DESKTOP-A06B9Q9 등)에 접속해
화면을 보고 마우스·키보드로 조작하는 ONVIA 앱. 밖에서 PC 상태를 확인하고 간단히
조작하는 용도(사용자가 고치지 않은 추정). 쓰는 사람은 본인뿐, 본인 PC끼리만.

## 2. 목표 / 목표 아님 / 실패로 볼 것

목표 (첫 버전):
- 등록된 컴퓨터 목록(이름, 썸네일), 누르면 접속. 새 컴퓨터는 PC판과 같은 코드 방식으로 등록.
- 원격 화면 보기: 가로·세로 회전, 두 손가락 확대·이동.
- 마우스: 기본은 터치패드 방식(손가락으로 화면 속 커서를 움직임). 한 번 탭 = 왼쪽 클릭,
  두 손가락 탭 = 오른쪽 클릭, 두 손가락 끌기 = 스크롤, 길게 눌렀다 끌기 = 드래그.
  버튼으로 직접 터치 모드(누른 곳을 클릭)로 바꿀 수 있음.
- 키보드: 버튼으로 폰 키보드를 띄움, 한글 입력 가능. 위에 특수키 줄
  (Ctrl, Alt, Shift, Win, Esc, Tab, 방향키, Del, Ctrl+Alt+Del은 다음 버전).
- 모니터 전환(PC판 모니터 1/2처럼).
- 글자 클립보드 양방향 동기화.
- APK로 빌드해 GitHub 릴리스에 올림(플레이스토어 아님).

목표 아님 (나중 버전): 소리, 파일 주고받기, 그림 클립보드, Ctrl+Alt+Del,
PC에서 폰을 조작(호스트 기능), iOS.

실패로 볼 것: 기존 PC판끼리의 연결이 바뀌거나 깨지는 것. PC판 사용자가 앱 때문에
무언가를 새로 해야 하는 것(PC 업데이트 한 번은 예외: 3.3 참고). 기기 등록의 보안
(코드 확인, 신뢰 기기)을 앱 때문에 느슨하게 하는 것.

## 3. 제약과 지금 코드에서 알게 된 것

3.1 다시 쓸 수 있는 Rust 크레이트 (Windows 의존 없음): `proto`, `signal`(MQTT),
`pairing`(신원, 코드 확인, peers 저장), `link`(QUIC 직접 연결,
`link::viewer_connect_code`, `link::viewer_connect_saved`), `xfer`의 클립보드 메시지 부분.

3.2 `session`은 `media`(Media Foundation H.264 디코더)와 `input`을 직접 씀
(crates/session/src/viewer.rs: `decode_loop`, `media::Decoder`). 안드로이드에서는
디코딩을 MediaCodec(하드웨어, Surface 출력)이 해야 하므로, 뷰어 세션에서
"완성된 H.264 프레임을 어디에 넘기나"를 바꿔 끼울 수 있게 나눠야 함. Windows 쪽 동작은
그대로 두고, `media`/`input` 의존은 `cfg(windows)`로 감쌈.

3.3 한글 입력: 호스트는 키를 스캔코드로만 넣음(`InputEvent::Key`). 폰 키보드는
조합된 글자("가")를 주므로 스캔코드로 바꿀 수 없음. 그래서 새 입력
`InputEvent::Text(String)`(맨 끝 변형)과 기능 비트 `features::TEXT_INPUT`을 추가하고,
호스트는 `KEYEVENTF_UNICODE`로 넣음. 이 비트를 알리지 않는 옛 PC에는 앱이 글자 입력
대신 "PC를 업데이트하세요"를 보여 줌(영문·숫자·특수키는 스캔코드로 계속 됨).
→ PC판 0.2.13+ 업데이트가 한 번 필요(6절의 UPnP·IPv6 후보도 같은 업데이트에 포함).

3.4 이 PC의 빌드 도구: Android SDK(platform android-34, build-tools 34), adb 있음.
없음: NDK, Rust 타깃 `aarch64-linux-android`, `cargo-ndk`, Gradle(래퍼로 받음),
안드로이드 빌드용 JDK 17/21(설치된 Java 27은 Android Gradle Plugin이 지원 안 함).
전부 다운로드가 필요하므로 사용자 허락을 받고 설치.

3.5 앱 신원: 앱은 자기 `Identity`(device_id, 키)를 앱 내부 저장소에 만들고, PC들의
신뢰 기기 목록에 "폰"으로 등록됨. PC판과 같은 코드 승인 흐름을 거침.

## 4. 방법 (검토한 것과 고른 것)

A. **Kotlin + Jetpack Compose 화면, Rust 핵심을 JNI 라이브러리로** (고름).
   연결·등록·입력 전송·클립보드는 Rust(`crates/mobile`, cdylib, `jni` 크레이트),
   화면·터치·키보드·영상 디코딩(MediaCodec → SurfaceView)은 Kotlin.
   장점: 폰 키보드(한글), 터치 제스처, 하드웨어 디코딩을 안드로이드 기본 방식대로 씀.
   단점: Kotlin과 Rust 두 언어, JNI 경계 코드.

B. 전부 Rust + egui(PC판 화면 코드 재사용, android-activity).
   안 고른 이유: egui의 안드로이드 IME(한글 조합)와 터치가 약하고, MediaCodec을
   쓰려면 어차피 JNI가 필요.

C. 다른 크로스플랫폼(Flutter 등). 안 고른 이유: Rust 핵심을 잇는 비용은 A와 같고
   도구만 하나 더 늘어남.

## 5. 구조 (A)

```
android/                      Gradle 프로젝트 (Kotlin, Compose, minSdk 26, target 34)
  app/src/main/java/.../      화면: 목록, 등록(코드 입력), 원격 화면, 설정
  app/src/main/jniLibs/       cargo-ndk가 넣는 libonvia_mobile.so (arm64-v8a)
crates/mobile/                Rust cdylib: JNI 함수들
  - start(data_dir): 신원·저장소 열기, MQTT 연결
  - peers() / rename / remove
  - connect_code(code) / connect_saved(id)  → 세션 핸들
  - 세션: 프레임 콜백(H.264 NAL 단위 + 크기 변경), send_input, set_text,
          모니터 목록/선택, 클립보드 텍스트 주고받기, close, 끝난 이유
crates/session/               뷰어 디코딩 단계를 바꿔 끼우게 분리 (Windows 동작 그대로)
crates/proto + app(호스트)     InputEvent::Text, features::TEXT_INPUT, KEYEVENTF_UNICODE
```

영상: 세션이 재조립한 프레임(Annex-B H.264)을 Kotlin의 MediaCodec에 넣고 SurfaceView에
그림. 디코더 오류가 이어지면 키프레임 요청(PC판과 같은 규칙).

입력 좌표: 원격 화면 좌표를 0..65535로 정규화해 `MouseAbs`(직접 터치) 또는
커서 위치를 앱이 들고 `MouseAbs`로 보냄(터치패드 모드도 절대 좌표, 화면에 커서 그림).

## 6. 검토에서 나온 것과 정한 것

- **모바일 데이터 연결 (사용자: LTE/5G에서도 꼭 돼야 함, 방법 1 선택):**
  `link`는 STUN 홀펀칭 직접 연결만 있음(중계 없음). 폰은 통신사 NAT 뒤라 들어오는
  연결을 못 받지만 나가는 연결은 됨 → **PC 쪽만 밖에서 닿게** 만든다.
  - 호스트(PC)가 자기 QUIC UDP 포트를 공유기에 UPnP(IGD)로 자동 매핑하고, 얻은
    공인 주소를 연결 후보로 알림. UPnP가 안 되면 설정에서 수동 포트포워딩 포트를 지정할
    수 있게 함(호스트가 그 포트로 고정해서 듣고, 공인 주소는 STUN으로 앎).
  - IPv6: 호스트와 뷰어가 전역 IPv6 주소도 후보로 알리고, IPv6 소켓으로도 시도
    (국내 LTE/5G는 IPv6가 흔함). 지금 세션 소켓은 IPv4 전용이라 이 부분을 넓힘.
  - 뷰어는 기존 홀펀칭과 새 후보들을 동시에 시도하고 먼저 된 것을 씀.
  - 옛 PC(0.2.12 이하)와의 연결은 지금 방식 그대로 되어야 함: 새 후보는 옛 버전이
    무시할 수 있는 방식(새 필드는 끝에, 또는 새 메시지 종류)으로 신호에 실음.
  - 중계 서버(방법 2)는 이번 범위 아님. 방법 1로 안 되는 경우(집 회선 자체가 통신사
    NAT)가 실제로 확인되면 다음 단계로 추가.
  - 이 연결 개선은 PC끼리 접속(학원→집)에도 그대로 도움이 됨.
  - 앱 없이 먼저 확인: PC를 폰 핫스팟(LTE)에 물려 지금 ONVIA로 집에 접속해 봄.
- **MQTT의 TLS:** 기본 브로커는 TCP 1883을 먼저 쓰고(내용은 앱이 따로 암호화), WSS는
  예비. 안드로이드에서 WSS 인증서는 `webpki-roots`를 mobile 빌드에만 켜는 식으로 처리하고
  PC 빌드 설정은 바꾸지 않음. (빌더 판단)
- **백그라운드:** 앱이 화면에 있을 때만 MQTT와 세션을 유지. 백그라운드로 가면 세션은
  잠깐(1분) 유지 후 끊음. 포그라운드 서비스는 첫 버전에 없음. (내 판단)
- **영상:** 호스트는 Media Foundation H.264를 Annex-B로 보냄(crates/media/src/encode.rs).
  키프레임에 SPS/PPS가 들어 있는지 첫 단계에서 실제 스트림으로 확인하고, 없으면
  `VideoConfig` 뒤에 보내도록 호스트를 고침(0.2.13에 포함). 폰 하드웨어 디코더가 못 푸는
  해상도면 `SetBitrate`/낮은 fps로 맞추고, 소프트웨어 디코더는 넣지 않음. (내 판단)
- **폰이 알리는 기능 비트:** `CLIP_TEXT | SET_FPS`만. 소리·파일·그림은 알리지 않음
  (호스트는 안 알린 스트림을 열지 않음). 앱 설정에 fps 30/60 선택. (내 판단)
- **등록 시 폰 표시:** 저장소 형식은 안 바꿈. 폰의 기기 이름을 "ONVIA 폰 (모델명)"으로
  보내 PC 신뢰 목록에 그렇게 보이게 함. (내 판단)
- **좌표:** `MouseAbs`는 지금 PC판과 같은 의미(선택한 모니터의 영상 기준 0..65535,
  app/src/ui/session.rs와 같은 계산)를 그대로 씀. 터치패드 모드 커서는 화면 가운데서 시작.
- **APK 서명:** 릴리스 키스토어를 저장소 밖(`%USERPROFILE%\.onvia\onvia-release.jks`)에
  만들고 비밀번호는 사용자가 정해 입력(나는 입력하지 않음). 키를 잃으면 업데이트 설치가
  안 되므로 백업 안내. 앱 버전은 PC판과 따로 1.0.0부터. (내 판단)
- **0.2.13 호스트 범위:** `InputEvent::Text`는 지금 키 입력과 같은 경로(입력 데스크톱을
  따라가는 SendInput 스레드)에서 `KEYEVENTF_UNICODE`로 넣음. 그 이상은 하지 않음.

## 7. 정해진 것 / 빌더에게 맡기는 것

정해진 것: 1~5절 전부, 패키지 이름 `com.onvia.remote`(빌더 판단, 사용자 확인 전),
arm64-v8a만 빌드, 앱 이름 ONVIA, 로고는 PC판 것.

빌더에게 맡김: 화면 세부 배치·색(PC판의 밝은 바탕, ONVIA 파란 강조를 따름),
제스처 세부 수치(탭 판정 거리·시간), 썸네일 저장 방식, 로그 파일 위치(앱 내부 저장소).
