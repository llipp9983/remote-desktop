//! The real `remote.exe --user-helper` against a stand-in agent (this test
//! process, which starts it and serves its pipe). Debug build: the helper saves
//! into `REMOTE_DESKTOP_DIR`.
use serde::{Deserialize, Serialize};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use xfer::{
    plan_push, read_msg, send_push, write_msg, CancellationToken, Duplex, Limits, Progress,
};

/// Mirrors of `app::helper::wire` (variant order = wire numbers).
#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum HelperHello {
    Main,
    Stream { token: u64 },
    Open { kind: u8 },
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum ToHelper {
    Clip(proto::ClipMsg),
    Connect { token: u64, kind: u8 },
}

const EXE: &str = env!("CARGO_BIN_EXE_remote");

fn pipe_name() -> String {
    format!(
        r"\\.\pipe\remote-helper-it-{}",
        uuid::Uuid::new_v4().simple()
    )
}

fn duplex(p: NamedPipeServer) -> Duplex {
    let (r, w) = tokio::io::split(p);
    Duplex {
        send: Box::new(w),
        recv: Box::new(r),
    }
}

fn client_pid(p: &NamedPipeServer) -> u32 {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
    let mut pid = 0;
    unsafe { GetNamedPipeClientProcessId(HANDLE(p.as_raw_handle()), &mut pid) }.unwrap();
    pid
}

/// Waits for a client on `listening`, then puts a fresh instance in its place.
async fn accept(name: &str, listening: &mut NamedPipeServer) -> NamedPipeServer {
    tokio::time::timeout(Duration::from_secs(15), listening.connect())
        .await
        .expect("the helper never connected")
        .unwrap();
    let next = ServerOptions::new().create(name).unwrap();
    std::mem::replace(listening, next)
}

async fn hello(d: &mut Duplex) -> Option<HelperHello> {
    tokio::time::timeout(
        Duration::from_secs(5),
        read_msg::<HelperHello>(&mut d.recv, 1024),
    )
    .await
    .expect("no hello")
    .unwrap_or(None)
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<i32> {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if let Some(st) = child.try_wait().unwrap() {
            return st.code();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    None
}

#[tokio::test(flavor = "multi_thread")]
async fn helper_saves_a_push_and_exits_with_the_agent() {
    let desk = tempfile::tempdir().unwrap();
    let local = tempfile::tempdir().unwrap();
    // Left by a helper that was killed mid-transfer: `--sweep` removes it.
    let stale = desk.path().join("~remote-00000000000000aa.partial");
    std::fs::create_dir_all(stale.join("d")).unwrap();
    std::fs::write(stale.join("d").join("half.bin"), "x").unwrap();
    {
        // Untouched for an hour (sweep_stale leaves folders younger than 10 minutes).
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
            .open(&stale)
            .unwrap();
        dir.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
    }
    let name = pipe_name();
    let mut listening = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&name)
        .unwrap();
    let mut child = Command::new(EXE)
        .args(["--user-helper", &name, "--sweep"])
        .env("REMOTE_DESKTOP_DIR", desk.path())
        .env("LOCALAPPDATA", local.path())
        .spawn()
        .unwrap();

    let main = accept(&name, &mut listening).await;
    assert_eq!(client_pid(&main), child.id());
    let mut main = duplex(main);
    assert_eq!(hello(&mut main).await, Some(HelperHello::Main));

    write_msg(
        &mut main.send,
        &ToHelper::Connect {
            token: 7,
            kind: proto::StreamKind::Push.tag(),
        },
    )
    .await
    .unwrap();
    let stream = accept(&name, &mut listening).await;
    assert_eq!(client_pid(&stream), child.id());
    let mut stream = duplex(stream);
    assert_eq!(
        hello(&mut stream).await,
        Some(HelperHello::Stream { token: 7 })
    );

    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("보고서.txt");
    std::fs::write(&file, "hello").unwrap();
    let plan = plan_push(&[file], &Limits::default()).unwrap();
    let saved = send_push(
        &plan,
        stream,
        &Progress::default(),
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(saved, Ok(vec!["보고서.txt".to_string()]));
    assert_eq!(
        std::fs::read_to_string(desk.path().join("보고서.txt")).unwrap(),
        "hello"
    );
    assert!(!stale.exists(), "stale staging folder not swept");

    // The agent going away (Main closed) ends the helper.
    drop(main);
    let code = tokio::task::spawn_blocking(move || wait_exit(&mut child, Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(code, Some(0));
    let log = std::fs::read_to_string(local.path().join(r"Remote\helper.log")).unwrap();
    assert!(log.contains("helper: connected"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn helper_refuses_a_pipe_its_parent_does_not_serve() {
    let local = tempfile::tempdir().unwrap();
    let name = pipe_name();
    let mut listening = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&name)
        .unwrap();
    // Started through cmd.exe: the helper's parent is cmd, not this process
    // (the pipe server), so the helper must leave without saying anything.
    let mut child = Command::new("cmd")
        .raw_arg(format!("/c \"\"{EXE}\" --user-helper {name}\""))
        .env("LOCALAPPDATA", local.path())
        .spawn()
        .unwrap();
    let mut conn = duplex(accept(&name, &mut listening).await);
    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(5), conn.recv.read(&mut buf))
        .await
        .expect("the helper neither spoke nor closed")
        .unwrap_or(0);
    assert_eq!(n, 0, "the helper wrote to a pipe it should not trust");
    let code = tokio::task::spawn_blocking(move || wait_exit(&mut child, Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(code, Some(1));
    let log = std::fs::read_to_string(local.path().join(r"Remote\helper.log")).unwrap();
    assert!(log.contains("is not the agent that started us"), "{log}");
}
