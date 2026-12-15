# 원격

내 컴퓨터끼리 쓰는 간단한 원격 데스크톱 (Windows).

- 계정 없음: 상대 PC의 코드(`XXXX-XXXX-XXXX`)를 한 번 입력하고, 상대 PC에서 한 번 허용하면 등록됩니다.
- 등록된 PC는 "내 컴퓨터" 목록의 버튼을 누르면 바로 연결됩니다. ✏ 버튼으로 이 PC에서만 보이는 이름을 붙일 수 있습니다.
- 게임 모드: `Ctrl+Alt+Shift+G`.

## 설치

`dist\RemoteSetup.exe`를 실행합니다. 관리자 권한은 필요 없습니다.

- 설치 위치: `%LOCALAPPDATA%\Programs\Remote`
- 로그인하면 자동으로 실행됩니다 (창은 최소화된 채로).
- 시작 메뉴와 바탕 화면에 바로 가기를 만듭니다.
- 다시 실행하면 업데이트합니다 (실행 중인 원격은 닫았다가 다시 켭니다).
- 제거: Windows 설정 → 앱 → "원격". 등록 정보(`%APPDATA%\Remote`)를 지울지는 제거할 때 묻습니다.
- 자동 설치/제거: `RemoteSetup.exe --silent`, `uninstall.exe --uninstall --silent`.

## 빌드

```powershell
.\build-installer.ps1
```

`dist\RemoteSetup.exe`가 만들어집니다 (release `remote.exe`를 담은 설치기).
