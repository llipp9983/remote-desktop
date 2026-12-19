# ONVIA Android Viewer App Implementation Plan (plan 2)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An Android app (APK on GitHub releases) that connects to the user's own ONVIA PCs, shows the screen and sends mouse, keyboard (Korean included) and text clipboard.

**Architecture:** Kotlin + Jetpack Compose for screens, touch, the soft keyboard and H.264 decoding (MediaCodec into a SurfaceView). The connection, pairing, input sending and clipboard stream are the existing Rust crates, wrapped by a new `crates/mobile` (an rlib with a pure-Rust `Core` that is tested on Windows, plus a thin JNI layer, built as `libonvia_mobile.so` for arm64-v8a). The `session` viewer gets a pluggable video sink so it builds without the Windows-only `media`/`input` crates; Windows behaviour stays the same.

**Tech Stack:** Rust (existing workspace, `jni` 0.21, `serde_json`, `webpki-roots`), cargo-ndk, Android NDK r27, Kotlin 2.x, Jetpack Compose, Android Gradle Plugin 8.x, JDK 17, JUnit 4 for JVM unit tests.

**Spec:** `docs/superpowers/specs/2026-12-19-android-viewer-design.md` (plan 1, PC 0.2.13, is done and released: `InputEvent::Text`, `features::TEXT_INPUT`, UPnP/IPv6/fixed port).

## Global Constraints

- Package `com.onvia.remote`, app name `ONVIA`, logo from `app/assets/logo.png`, versionName `1.0.0`, versionCode 1. minSdk 26, targetSdk/compileSdk 34. ABI arm64-v8a only.
- Features the phone announces: `features::CLIP_TEXT | features::SET_FPS` only. The app settings offer fps 30/60 (default 30).
- Device name sent at pairing: `ONVIA 폰 (<Build.MODEL>)`. The pairing store format does not change.
- The app keeps MQTT and sessions only while visible: in the background a session (and the MQTT connection) is kept 1 minute, then closed. No foreground service.
- `MouseAbs` means what it means on the PC viewer: 0..65535 across the decoded video picture of the selected monitor (`app/src/ui/session.rs` ~1415). The touchpad cursor starts at the picture centre.
- Text typed on the phone goes as `InputEvent::Text` only when the host's features include `TEXT_INPUT`; otherwise ASCII goes as scancodes (US layout) and anything else shows `PC를 업데이트하세요 (0.2.13 이상)`.
- No PC behaviour changes. Any new enum variant goes last (postcard). Old PCs (0.2.12) must still connect (text input degrades as above).
- Pairing security unchanged: the phone is registered only through the PC's code approval flow.
- UI copy is Korean, plain. Colours follow the PC app: ground `#F4F5F7`, ink `#1B222E`, muted `#676F7C`, line `#E1E4E9`, accent `#0052D9`, accent tint `#E3ECFC`.
- Release keystore at `%USERPROFILE%\.onvia\onvia-release.jks`, its passwords in `%USERPROFILE%\.onvia\keystore.properties`; the user creates both and types the passwords. Never commit them, never type them.
- The project path contains non-ASCII characters (`D:\ai\원격 프로그램`): `android/gradle.properties` sets `android.overridePathCheck=true`. If a tool still fails on the path, build through `subst O: "D:\ai\원격 프로그램"` (record as a ruling).
- Every toolchain download (Task 0) needs the user's explicit yes first.

## Review Focus

1. A 0.2.12 PC (no `TEXT_INPUT`): typing Hangul shows the update notice and sends nothing; English letters, digits and the special-key row still work (Task 8 test `ascii_goes_as_scancodes_without_text_input`).
2. The host changes resolution or monitor mid-session: the decoder is reconfigured to the new size and the picture continues, not frozen or stretched (Task 1 test `sink_hears_the_new_size_before_the_next_frame`, Task 7 test `transform_follows_a_new_video_size`).
3. Decoder errors or a full MediaCodec input queue: the app asks for a keyframe, at most every 200 ms, and recovers (Task 3 test `keyframe_requests_are_rate_limited`).
4. App sent to the background and back within 1 minute keeps the session; after 1 minute it is closed and the list shows again with no crash (Task 9 test `background_closes_after_a_minute_only`).
5. The pasted or copied text is huge (over 1 MiB) or comes back as an echo of what the phone just sent: nothing is sent or set twice, and oversize text is not sent (Task 4 test `oversize_and_echoed_text_is_not_sent`).

---

### Task 0: Toolchain (needs the user's yes before any download)

**Files:**
- Create: `docs/android-build.md` (Korean: what is installed where, how to build)

- [ ] **Step 1:** Ask the user in one message to approve these downloads, with sizes: Rust target `aarch64-linux-android` (rustup, ~60 MB); `cargo install cargo-ndk` (source build); Android NDK `ndk;27.2.12479018` via the existing `sdkmanager` (~1 GB); JDK 17 (Eclipse Temurin zip from adoptium.net, ~190 MB, unzipped to `%USERPROFILE%\.onvia\jdk-17`); Gradle 8.9 distribution (fetched once by the Gradle wrapper, ~130 MB). Wait for a clear yes.
- [ ] **Step 2:** Install them. Set nothing machine-wide: the build scripts set `JAVA_HOME`, `ANDROID_NDK_HOME` per run.
- [ ] **Step 3:** Verify: `rustup target list --installed` lists `aarch64-linux-android`; `cargo ndk --version`; `"$JAVA_HOME/bin/java" -version` says 17; NDK folder exists.
- [ ] **Step 4:** Verify the existing crates cross-build: `cargo ndk -t arm64-v8a check -p proto -p pairing -p signal -p link`. Expected: success (ring builds with the NDK clang). A failure here is a finding to fix before Task 1 (ledger it).
- [ ] **Step 5:** Write `docs/android-build.md`. Commit `docs: Android build toolchain`.

### Task 1: Pluggable video sink in `session`; Windows-only parts behind `cfg(windows)`

**Files:**
- Modify: `crates/session/Cargo.toml` (`media`, `input`, and dev-dep `desktop` under `[target.'cfg(windows)'.dependencies]`)
- Modify: `crates/session/src/lib.rs` (gate `host` module, `InputSink` impls, `FrameSource`/`SourceEvent`, `SessionError::Media`, `Rect` use)
- Modify: `crates/session/src/viewer.rs` (decode loop over a `VideoSink`)
- Test: `crates/session/src/viewer.rs` tests; `crates/session/tests/loopback.rs` unchanged and still green

**Interfaces:**
- Produces:
  ```rust
  pub trait VideoSink: Send + 'static {
      /// One complete Annex-B access unit. Err = it could not be decoded.
      fn frame(&mut self, data: &[u8], keyframe: bool) -> Result<(), String>;
      /// The picture size changed (`VideoConfig`); called before the next frame.
      fn resized(&mut self, _width: u32, _height: u32) {}
      /// After DECODER_REBUILD_AFTER errors in a row. Err keeps the old decoder.
      fn rebuild(&mut self) -> Result<(), String> { Ok(()) }
  }
  pub type SinkFactory = Box<dyn FnOnce() -> Result<Box<dyn VideoSink>, SessionError> + Send>;
  impl ViewerSession {
      pub async fn start_with_sink(link: Link, features: u32, handler: Option<Arc<dyn StreamHandler>>, make_sink: SinkFactory) -> Result<ViewerSession>;
  }
  ```
  `make_sink` runs on the decode thread (MF must be created there). On Windows `start_with` = `start_with_sink` with the Media Foundation sink, which keeps today's `latest_frame`, `on_frame` and decoded-fps stats; `latest_frame` and `on_frame` exist only on Windows. Frames counted in `Stats.fps` = frames the sink accepted.
- Spec 6 asks to check that keyframes carry SPS/PPS: already true, the host encoder prepends them to every keyframe (`crates/media/src/encode.rs:679`). No host change.
- `resized` is driven from `shared.video_size`: the decode loop compares it before each frame (a keyframe always follows `VideoConfig`).

- [ ] **Step 1: Write the failing tests** (viewer.rs, using `link::testutil::linked_pair` and `run_host_with` with a fake `FrameSource` that emits `SourceEvent::Resized` and `EncodedFrame { data: vec![n; 10], keyframe }`):
  - `custom_sink_gets_every_frame`: a recording sink receives the frames' bytes in order, the first with `keyframe == true`.
  - `sink_hears_the_new_size_before_the_next_frame`: after the source switches from 640x360 to 1280x720, the recorded calls are `resized(640,360)`, frames, `resized(1280,720)`, then frames.
  - `failing_sink_is_rebuilt_after_five_errors`: a sink whose `frame` always errs gets `rebuild()` once after 5 frames, and the host sees a `RequestKeyframe`.
- [ ] **Step 2: Run** `cargo test -p session --lib` — fail (no `start_with_sink`).
- [ ] **Step 3: Implement.** Keep `DecodeErrors` and the keyframe-request rules as they are.
- [ ] **Step 4: Run** `cargo test -p session` (all, incl. loopback) and `cargo test --workspace` — pass. `cargo ndk -t arm64-v8a check -p session` — success.
- [ ] **Step 5: Commit** `session: pluggable video sink; Windows-only parts behind cfg(windows)`.

### Task 2: WSS brokers on Android (`webpki-roots`)

**Files:**
- Modify: `crates/signal/Cargo.toml` (feature `webpki = ["dep:webpki-roots"]`), `crates/signal/src/mqtt.rs` (~105)

**Interfaces:**
- Produces: with feature `webpki`, WSS brokers use a rustls `ClientConfig` whose roots are `webpki_roots::TLS_SERVER_ROOTS`; without it nothing changes (`Transport::wss_with_default_config()`). The PC build does not enable the feature.

- [ ] **Step 1: Write the failing test** `webpki_roots_are_loaded` (`#[cfg(feature = "webpki")]`): `wss_client_config().root_store_len() > 100` (helper returns the config and count).
- [ ] **Step 2: Run** `cargo test -p signal --features webpki webpki` — fail.
- [ ] **Step 3: Implement** `fn wss_transport() -> Transport`.
- [ ] **Step 4: Run** `cargo test -p signal` and `cargo test -p signal --features webpki` — pass.
- [ ] **Step 5: Commit** `signal: webpki roots for WSS brokers (feature, used by the phone)`.

### Task 3: `crates/mobile` core: store, peers, connect, session events, input

**Files:**
- Create: `crates/mobile/Cargo.toml` (`crate-type = ["rlib", "cdylib"]`, name `onvia_mobile`; deps `proto`, `pairing`, `link`, `signal` with `webpki`, `session`, `tokio`, `serde`, `serde_json`, `uuid`, `jni = "0.21"`)
- Create: `crates/mobile/src/lib.rs`, `src/core.rs`, `src/log.rs`
- Test: `crates/mobile/src/core.rs` tests (run on Windows; host side via `session::run_host_with` and `link::testutil`)

**Interfaces:**
- Produces (pure Rust, no JNI types):
  ```rust
  pub trait Listener: Send + Sync + 'static {
      fn waiting_approval(&self);
      fn connected(&self, peer_name: &str, host_features: u32);
      fn failed(&self, message: &str);            // ConnectError's Korean text
      fn resized(&self, width: u32, height: u32);
      fn frame(&self, data: &[u8], keyframe: bool);
      fn monitors(&self, json: &str);             // {"current":"\\.\DISPLAY1","list":[MonitorInfo fields as JSON]}
      fn clipboard(&self, text: &str, private: bool); // Task 4 wires it; private = PC sent PrivateText
      fn ended(&self, message: &str);             // same wording as app/src/ui/session.rs:268
  }
  pub struct Core;  // owns a multi-thread tokio runtime, Arc<Mutex<Store>>, Option<Arc<dyn Signal>>
  impl Core {
      pub fn start(data_dir: &Path, device_name: &str) -> Result<Core, String>; // sets identity name, saves it, opens log, connects MQTT in the background
      pub fn peers_json(&self) -> String;          // [{"id","name","alias"}]
      pub fn rename(&self, id: &str, name: &str) -> Result<(), String>;
      pub fn remove(&self, id: &str) -> Result<(), String>;
      pub fn connect_code(&self, code: &str, l: Arc<dyn Listener>) -> u64;  // session handle, events follow on `l`
      pub fn connect_saved(&self, id: &str, l: Arc<dyn Listener>) -> u64;
      pub fn send(&self, h: u64, ev: InputEvent);
      pub fn text(&self, h: u64, s: &str) -> bool;  // false if host lacks TEXT_INPUT; splits at MAX_TEXT_INPUT chars
      pub fn select_monitor(&self, h: u64, device: &str);
      pub fn set_fps(&self, h: u64, fps: u32);
      pub fn request_keyframe(&self, h: u64);       // at most every KEYFRAME_REQUEST_INTERVAL
      pub fn close(&self, h: u64);
      pub fn pause(&self);                          // background: after 60 s close sessions, drop MQTT
      pub fn resume(&self);                         // foreground: cancel the timer, reconnect MQTT if dropped
  }
  pub const PHONE_FEATURES: u32 = features::CLIP_TEXT | features::SET_FPS;
  ```
  The mobile `VideoSink` forwards to `Listener::frame`/`resized` and always returns `Ok`. A per-session watcher task polls every 100 ms for monitor changes and the end.

- [ ] **Step 1: Write the failing tests:**
  - `session_events_reach_the_listener`: fake host source 640x360 → listener records `connected`, `resized(640,360)`, then frames with the source's bytes.
  - `input_reaches_the_host`: `send(MouseAbs{x:32768,y:32768})` and `send(Key{0x1E,false,true})` arrive at the host's recording `InputSink` in order.
  - `text_needs_the_host_feature`: host announcing `features::ALL` → `text("한글")` is true and the host sink gets `Text("한글")`; host announcing `ALL & !TEXT_INPUT` → false, nothing sent. A 2500-char string arrives as 3 `Text` events (1000, 1000, 500 chars).
  - `keyframe_requests_are_rate_limited`: 10 `request_keyframe` calls within 50 ms → the host sees 1 `RequestKeyframe` (allow at most 2).
  - `host_closing_tells_the_listener`: host stops → `ended("상대 컴퓨터에서 연결을 끊었습니다")`.
  - `device_name_is_saved`: `Core::start(dir, "ONVIA 폰 (Pixel 8)")` then `Store::open(dir)` has that identity name.
- [ ] **Step 2: Run** `cargo test -p mobile` — fail.
- [ ] **Step 3: Implement.** Logging: `log.rs` appends to `<data_dir>/onvia.log` (cap 1 MiB, keep one old file) and is passed to `link::set_log`.
- [ ] **Step 4: Run** `cargo test -p mobile`, `cargo clippy -p mobile --all-targets`, `cargo ndk -t arm64-v8a build -p mobile --release` — pass.
- [ ] **Step 5: Commit** `mobile: Rust core for the Android app (connect, session events, input)`.

### Task 4: Text clipboard over the `Clip` stream

**Files:**
- Create: `crates/mobile/src/clip.rs`
- Modify: `crates/mobile/src/core.rs` (`set_clipboard`, listener `clipboard`)

**Interfaces:**
- Produces: `Core::set_clipboard(&self, h: u64, text: &str)`; incoming `ClipMsg::Text`/`PrivateText` → `Listener::clipboard(text, private)`; `Files`/`Image` ignored. Framing is byte-identical to `xfer::write_msg` (u32 LE length + postcard). `pub const MAX_CLIP_TEXT: usize = 1024 * 1024` (= `xfer::MAX_TEXT`). The stream is opened like the PC viewer does (`app/src/clipsync.rs` `for_viewer`: wait for peer features, open `StreamKind::Clip` only if `CLIP_TEXT`).

- [ ] **Step 1: Write the failing tests:**
  - `framing_matches_xfer` (`#[cfg(windows)]`, `xfer` as a Windows-only dev-dependency): our frame of `ClipMsg::Text("가나")` equals `xfer::write_msg`'s bytes, and `MAX_CLIP_TEXT == xfer::MAX_TEXT`.
  - `text_goes_both_ways`: with a host `StreamHandler` test double that echoes nothing but records, `set_clipboard("hello")` reaches the host as `ClipMsg::Text("hello")`; a host-sent `ClipMsg::Text("from pc")` reaches `Listener::clipboard`.
  - `oversize_and_echoed_text_is_not_sent`: a 1 MiB + 1 byte string sends nothing; calling `set_clipboard("from pc")` right after receiving `"from pc"` sends nothing; a repeat of the last sent text sends nothing.
- [ ] **Step 2: Run** `cargo test -p mobile clip` — fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p mobile` — pass.
- [ ] **Step 5: Commit** `mobile: text clipboard sync`.

### Task 5: JNI layer and the Android build script

**Files:**
- Create: `crates/mobile/src/jni.rs` (`#[no_mangle] extern "system" fn Java_com_onvia_remote_core_Native_<name>`), `build-android.ps1`
- Create: `android/app/src/main/java/com/onvia/remote/core/Native.kt` (the `external fun` declarations and the `SessionListener` interface)

**Interfaces:**
- Produces (`Native.kt`): `start(dataDir: String, deviceName: String): Boolean`, `peersJson(): String`, `rename(id, name): Boolean`, `remove(id): Boolean`, `connectCode(code: String, l: SessionListener): Long`, `connectSaved(id: String, l: SessionListener): Long`, `mouseAbs(h, x: Int, y: Int)`, `mouseButton(h, button: Int /*0 left,1 right,2 middle*/, down: Boolean)`, `wheel(h, dx: Int, dy: Int)`, `key(h, scancode: Int, extended: Boolean, down: Boolean)`, `text(h, s: String): Boolean`, `selectMonitor(h, device: String)`, `setFps(h, fps: Int)`, `requestKeyframe(h)`, `setClipboard(h, text: String)`, `close(h)`, `pause()`, `resume()`. `SessionListener` mirrors the Rust `Listener` (`onFrame(data: ByteArray, keyframe: Boolean)` etc.). One `Core` per process in a `OnceLock`; the `JavaVM` is kept and listener calls attach the calling thread (`attach_current_thread_as_daemon`); the listener is held as a `GlobalRef`.
- `build-android.ps1`: sets `JAVA_HOME`/`ANDROID_NDK_HOME`, runs `cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p mobile`, then `android/gradlew assembleDebug` or `assembleRelease` (`-Release` switch).

- [ ] **Step 1: Write the failing test** `every_kotlin_external_has_a_jni_function` (in `jni.rs` tests): parse `android/.../Native.kt` for `external fun (\w+)` and assert `jni.rs` source contains `Java_com_onvia_remote_core_Native_<name>` for each, and no extra ones.
- [ ] **Step 2: Run** `cargo test -p mobile jni` — fail.
- [ ] **Step 3: Implement.** Never panic across JNI: wrap bodies in `catch_unwind`, return false/0 on failure, log it.
- [ ] **Step 4: Run** `cargo test -p mobile`; `cargo ndk -t arm64-v8a build -p mobile --release`; check exports with `llvm-nm -D` (NDK) on the `.so` — all names present.
- [ ] **Step 5: Commit** `mobile: JNI layer and build-android.ps1`.

### Task 6: Android project, computer list and pairing by code

**Files:**
- Create: `android/` Gradle project (wrapper 8.9, AGP 8.5+, Kotlin, Compose BOM), `android/gradle.properties` (`android.overridePathCheck=true`), `android/app/build.gradle.kts`, `AndroidManifest.xml` (INTERNET, ACCESS_NETWORK_STATE; one activity, `configChanges` for rotation), launcher icon from `app/assets/logo.png`
- Create: `ui/Theme.kt`, `ui/HomeScreen.kt` (list: name or alias, thumbnail, rename/remove via long press), `ui/AddScreen.kt` (code entry, "PC에서 승인을 기다리는 중", error text), `data/Peers.kt` (JSON → `Peer(id, name, alias)`), `data/Thumbs.kt` (PNG per peer id in `filesDir/thumbs`)
- Modify: `.gitignore` (`android/.gradle`, `android/build`, `android/app/build`, `android/local.properties`, `jniLibs`)
- Test: `android/app/src/test/java/com/onvia/remote/data/PeersTest.kt`

- [ ] **Step 1: Write the failing test** `PeersTest.parsesListAndPrefersAlias`: `[{"id":"a","name":"DESKTOP-A06B9Q9","alias":"서버컴"},{"id":"b","name":"집","alias":null}]` → 2 peers, display names `서버컴`, `집`; `[]` → empty; malformed JSON → empty, no throw.
- [ ] **Step 2: Run** `android/gradlew -p android testDebugUnitTest` — fail.
- [ ] **Step 3: Implement.** `Native.start(filesDir, "ONVIA 폰 (${Build.MODEL})")` in `Application.onCreate`.
- [ ] **Step 4: Run** unit tests and `build-android.ps1` (debug) — APK in `android/app/build/outputs/apk/debug/`.
- [ ] **Step 5: Commit** `android: project, computer list, pairing by code`.

### Task 7: Remote screen: decoding, rotation, zoom, monitors

**Files:**
- Create: `ui/RemoteScreen.kt` (SurfaceView, top bar: 모니터, 키보드, 마우스 모드, 닫기), `video/H264Decoder.kt` (MediaCodec `video/avc`, Surface output, reconfigure on `onResized`, `dequeueInputBuffer(10 ms)` miss → drop frame and `requestKeyframe`; `CodecException` → reset codec, `requestKeyframe`), `video/ViewTransform.kt`
- Test: `android/app/src/test/.../video/ViewTransformTest.kt`

**Interfaces:**
- Produces `ViewTransform(viewW, viewH, videoW, videoH)`: `fit()` letterboxes the picture; `zoom(factor, focusX, focusY)` clamps scale to 1..5; `pan(dx, dy)` keeps the picture covering the view where it can; `toRemote(x, y): Pair<Int, Int>?` = 0..65535 over the picture (null outside it); `toView(rx, ry)` the inverse (for the cursor).

- [ ] **Step 1: Write the failing tests:** `fitLetterboxesWideVideo` (1920x1080 in 1080x2000 view → picture rect (0, 696, 1080, 1304)); `centreMapsTo32768`; `outsideThePictureIsNull`; `zoomIsClampedAndKeepsTheFocusPoint`; `toViewIsTheInverseOfToRemote` (±1 px); `transform_follows_a_new_video_size` (resize to 1280x720 refits, scale back to 1).
- [ ] **Step 2: Run** `gradlew testDebugUnitTest` — fail.
- [ ] **Step 3: Implement.** Monitor list from `onMonitors`; picking one calls `selectMonitor`. Settings: fps 30/60 → `setFps` at connect.
- [ ] **Step 4: Run** unit tests; build the debug APK.
- [ ] **Step 5: Commit** `android: remote screen (MediaCodec, rotation, zoom, monitors)`.

### Task 8: Mouse gestures and keyboard

**Files:**
- Create: `input/Gestures.kt` (pure state machine fed `down/move/up` with pointer ids and times), `input/KeyMap.kt` (ASCII → scancode + shift; special keys), `ui/KeyInputView.kt` (a focusable View with `onCreateInputConnection`: send on `commitText` and `finishComposingText`; show composing text in a strip above the key row; `deleteSurroundingText`/backspace → scancode 0x0E; Enter → 0x1C), `ui/KeyRow.kt` (Ctrl, Alt, Shift, Win, Esc, Tab, ←↑→↓, Del; Ctrl/Alt/Shift/Win stick until the next key)
- Test: `GesturesTest.kt`, `KeyMapTest.kt`

**Interfaces:**
- `Gestures` emits `Move(dx, dy)` (touchpad: cursor delta, scaled ×1.5), `Click(LEFT|RIGHT)`, `Scroll(dy)` (one wheel step 120 per 40 px), `DragStart`, `DragEnd`; direct mode emits `Tap(x, y)` / `DragAt(x, y)`. Tap = up within 200 ms and 12 dp; long press = 400 ms.
- Text routing: `Native.text` when `host_features & TEXT_INPUT`; else each ASCII char via `KeyMap` scancodes (Shift down/up around it when needed); other chars → toast `PC를 업데이트하세요 (0.2.13 이상)`.

- [ ] **Step 1: Write the failing tests:** `oneFingerTapIsLeftClick`; `twoFingerTapIsRightClick`; `twoFingerDragScrolls` (80 px up → 2 wheel steps); `longPressThenMoveDrags` (`DragStart`, moves, `DragEnd`); `slowSmallMoveIsNotATap`; `ascii_goes_as_scancodes_without_text_input` (`KeyMap.forChar('A')` = Shift + 0x1E, `'1'` = 0x02, `'!'` = Shift + 0x02, `'가'` = null).
- [ ] **Step 2: Run** `gradlew testDebugUnitTest` — fail.
- [ ] **Step 3: Implement**; the cursor is drawn over the SurfaceView at `toView` of the cursor position.
- [ ] **Step 4: Run** unit tests; build the debug APK.
- [ ] **Step 5: Commit** `android: touchpad and direct-touch mouse, keyboard with Korean`.

### Task 9: Clipboard, background, thumbnails

**Files:**
- Create: `app/Lifecycle.kt` (`BackgroundTimer(clock)`), `data/ClipBridge.kt` (Android `ClipboardManager` ↔ `Native.setClipboard`/`onClipboard`; text the PC sent as `PrivateText` is set with `ClipDescription.EXTRA_IS_SENSITIVE` on API 33+)
- Modify: `RemoteScreen.kt` (save a thumbnail with `PixelCopy` of the SurfaceView when leaving the session)
- Test: `LifecycleTest.kt`

- [ ] **Step 1: Write the failing test** `background_closes_after_a_minute_only`: with a fake clock, `onStop` at t=0, `onStart` at 59 s → no close; `onStop` at 100 s and nothing until 160 s → close fires once at 160 s.
- [ ] **Step 2: Run** — fail.
- [ ] **Step 3: Implement.** `onStop` → `Native.pause()` and the timer; `onStart` → `Native.resume()`. The clipboard is read when the session starts and on `OnPrimaryClipChangedListener` (foreground only, Android 10+ rule).
- [ ] **Step 4: Run** unit tests; build the debug APK.
- [ ] **Step 5: Commit** `android: clipboard, background timeout, thumbnails`.

### Task 10: Release APK 1.0.0

**Files:**
- Modify: `android/app/build.gradle.kts` (release signing from `%USERPROFILE%\.onvia\keystore.properties`; missing file → release build stops with a Korean message)
- Create: `docs/manual-tests/android-viewer.md` (Korean: install, pair by code with 집, touchpad/keyboard/Korean/clipboard/monitor/rotation checks, LTE check, background 1 min)

- [ ] **Step 1:** Give the user the `keytool` command (validity 10000 days, alias `onvia`) and the `keystore.properties` template to fill in themselves; remind them to back up both. Wait until they say it is done.
- [ ] **Step 2:** `build-android.ps1 -Release`; `apksigner verify --print-certs` on the APK.
- [ ] **Step 3:** Commit `android: 1.0.0 release build, manual test list`; push the branch.
- [ ] **Step 4:** `gh release create android-v1.0.0` with `ONVIA-1.0.0.apk`, Korean notes (what it does, needs PC 0.2.13 for Korean typing, how to install from unknown sources), `SHA-256: <hex>`. Check the asset digest.
- [ ] **Step 5:** Ask the user to install it and run `docs/manual-tests/android-viewer.md`.
