# 원격

내 컴퓨터끼리 쓰는 간단한 원격 데스크톱 (Windows).

- 계정 없음: 상대 PC의 코드(`XXXX-XXXX-XXXX`)를 한 번 입력하고, 상대 PC에서 한 번 허용하면 등록됩니다.
- 등록된 PC는 "내 컴퓨터" 목록의 버튼을 누르면 바로 연결됩니다. ✏ 버튼으로 이 PC에서만 보이는 이름을 붙일 수 있습니다.
- 게임 모드: `Ctrl+Alt+Shift+G`.

## 설치

`dist\RemoteSetup.exe`를 실행합니다. 처음 한 번 관리자 승인(UAC 창)이 필요합니다.

- 설치 위치: 기본은 `%ProgramFiles%\Remote` (컴퓨터 전체에 설치). 설치할 때 [아니요]로 다른 폴더를 고르면 그 안의 `Remote` 폴더에 설치합니다 (내 PC의 고정 NTFS 드라이브에서, 일반 사용자가 바꿀 수 없는 위치만 됩니다. 예: `D:\` → `D:\Remote`). 조용한 설치는 `RemoteSetup.exe /S /D=D:\경로`. 업데이트는 같은 위치에 합니다.
- "원격 호스트" 서비스가 부팅할 때 자동으로 시작됩니다. 그래서 로그인하기 전의 로그인 화면, 잠금 화면, UAC 창에서도 다른 PC에서 보고 조작할 수 있습니다.
- 접속 중 뷰어의 [Ctrl+Alt+Del] 버튼으로 상대 PC에 Ctrl+Alt+Del을 보낼 수 있습니다 (상대 PC에 이 버전이 설치되어 있어야 합니다).
- 이 PC의 모든 Windows 계정이 새 기기 접속을 허용하고 등록된 기기 목록을 관리할 수 있습니다 (허용 창은 지금 모니터 앞에서 쓰는 계정에만 뜹니다). 그러니 내 PC에만 설치하세요.
- 로그인하면 원격 창이 최소화된 채로 열립니다. 시작 메뉴와 바탕 화면에 바로 가기도 만듭니다.
- 예전(사용자별) 설치가 있으면 자동으로 정리하고, 코드와 등록한 기기는 그대로 유지합니다.
- 다시 실행하면 업데이트합니다 (실행 중인 원격은 닫았다가 다시 켭니다).
- 제거: Windows 설정 → 앱 → "원격". 등록 정보(`%ProgramData%\Remote`, `%APPDATA%\Remote`)를 지울지는 제거할 때 묻습니다.
- 자동 설치/제거: `RemoteSetup.exe --silent`, `uninstall.exe --uninstall --silent`.
- SmartScreen이나 Defender가 막으면 "추가 정보 → 실행"을 누르거나, 설치 파일과 설치 폴더를 Defender 제외 목록에 추가하세요.
- 설치하지 않고 `remote.exe`만 실행하면 로그인 전 화면과 Ctrl+Alt+Del은 안 됩니다.

설치 후 확인 방법은 `docs/manual-tests/phase3-service.md`에 있습니다.

## 개발

관리자 권한 없이도 에이전트와 화면을 한 PC에서 돌려 볼 수 있습니다 (서비스·로그인 화면은 제외).

```powershell
$env:REMOTE_DATA_DIR = "D:\rt\agent"; $env:REMOTE_PIPE_NAME = "\\.\pipe\remote-dev"
cargo run -p app -- --agent      # 한 창에서
cargo run -p app                  # 다른 창에서 (같은 환경 변수를 설정)
```

## 빌드

```powershell
.\build-installer.ps1
```

`dist\RemoteSetup.exe`가 만들어집니다 (release `remote.exe`를 담은 설치기).
