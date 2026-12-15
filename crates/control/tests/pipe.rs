//! Real named-pipe round trips: one server, clients in the same process.

use control::{
    open_client, probe, read_msg, write_msg, ClientMsg, ControlClient, ControlServer, HostCommand, HostStatus,
    NetState, PipeProbe, ServerMsg, PIPE_SDDL, PROTOCOL_VERSION,
};
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use uuid::Uuid;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::GetCurrentProcessId;

type Console = Arc<dyn Fn() -> Option<u32> + Send + Sync>;

fn pipe() -> String {
    format!(r"\\.\pipe\remote-test-{}", Uuid::new_v4())
}

fn my_session() -> u32 {
    let mut s = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut s).unwrap() };
    s
}

fn console() -> (Arc<AtomicU32>, Console) {
    let cell = Arc::new(AtomicU32::new(my_session()));
    let c = cell.clone();
    (cell, Arc::new(move || Some(c.load(Ordering::SeqCst))))
}

fn status(code: &str) -> HostStatus {
    HostStatus { code: code.into(), trusted: vec![], sessions: vec![], net: NetState::Ready, sas: false, auto_accept_code: true }
}

async fn next(rx: &mut UnboundedReceiver<ServerMsg>) -> ServerMsg {
    timeout(Duration::from_secs(5), rx.recv()).await.expect("timed out").expect("channel closed")
}

/// Connects and waits for the first `Status`, so the server has registered the client.
async fn join(name: &str, expect: &HostStatus) -> (ControlClient, UnboundedReceiver<ServerMsg>) {
    let (c, mut rx) = ControlClient::connect(name, true).await.unwrap();
    assert_eq!(next(&mut rx).await, ServerMsg::Status(expect.clone()));
    (c, rx)
}

#[tokio::test]
async fn status_reaches_every_client_and_late_joiners() {
    let name = pipe();
    let (_cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    let s1 = status("AAAA-AAAA-AAAA");
    let s2 = status("BBBB-BBBB-BBBB");
    server.set_status(s1.clone());
    let (_a, mut arx) = join(&name, &s1).await;
    server.set_status(s2.clone());
    assert_eq!(next(&mut arx).await, ServerMsg::Status(s2.clone()));
    let (_b, _brx) = join(&name, &s2).await;
}

async fn cmd(rx: &mut UnboundedReceiver<HostCommand>) -> HostCommand {
    timeout(Duration::from_secs(5), rx.recv()).await.expect("timed out").expect("channel closed")
}

#[tokio::test]
async fn commands_are_forwarded() {
    let name = pipe();
    let (_cell, con) = console();
    let (server, mut cmds) = ControlServer::bind(&name, con).unwrap();
    let s = status("CCCC-CCCC-CCCC");
    server.set_status(s.clone());
    let (a, _arx) = join(&name, &s).await;
    let id = Uuid::new_v4();
    a.send(ClientMsg::RemoveTrusted { device_id: id });
    assert_eq!(cmd(&mut cmds).await, HostCommand::RemoveTrusted(id));
    a.send(ClientMsg::Disconnect { session: 4 });
    assert_eq!(cmd(&mut cmds).await, HostCommand::Disconnect(4));
    a.send(ClientMsg::RegenerateCode);
    assert_eq!(cmd(&mut cmds).await, HostCommand::RegenerateCode);
    // Carries the requesting client's session, for the agent's log.
    a.send(ClientMsg::SetAutoAcceptCode { on: false });
    assert_eq!(cmd(&mut cmds).await, HostCommand::SetAutoAcceptCode { on: false, session: my_session() });
    a.send(ClientMsg::SetAutoAcceptCode { on: true });
    assert_eq!(cmd(&mut cmds).await, HostCommand::SetAutoAcceptCode { on: true, session: my_session() });
}

#[tokio::test]
async fn auto_accept_setting_only_from_the_console_session() {
    let name = pipe();
    let (cell, con) = console();
    let (server, mut cmds) = ControlServer::bind(&name, con).unwrap();
    let s = status("GGGG-HHHH-JJJJ");
    server.set_status(s.clone());
    let (a, _arx) = join(&name, &s).await;
    // A client outside the console session (e.g. over Remote Desktop) cannot
    // change who may connect: ignored, while its other commands still go through.
    cell.store(my_session().wrapping_add(1), Ordering::SeqCst);
    a.send(ClientMsg::SetAutoAcceptCode { on: true });
    a.send(ClientMsg::RegenerateCode);
    assert_eq!(cmd(&mut cmds).await, HostCommand::RegenerateCode);
    // Back on the console: forwarded.
    cell.store(my_session(), Ordering::SeqCst);
    a.send(ClientMsg::SetAutoAcceptCode { on: false });
    assert_eq!(cmd(&mut cmds).await, HostCommand::SetAutoAcceptCode { on: false, session: my_session() });
}

#[tokio::test]
async fn auto_accept_setting_ignored_without_a_console_session() {
    let name = pipe();
    let (server, mut cmds) = ControlServer::bind(&name, Arc::new(|| None)).unwrap();
    let s = status("KKKK-LLLL-MMMM");
    server.set_status(s.clone());
    let (a, _arx) = join(&name, &s).await;
    a.send(ClientMsg::SetAutoAcceptCode { on: true });
    a.send(ClientMsg::RegenerateCode);
    assert_eq!(cmd(&mut cmds).await, HostCommand::RegenerateCode);
}

#[tokio::test]
async fn approval_goes_to_console_client_first_answer_wins() {
    let name = pipe();
    let (_cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    let server = Arc::new(server);
    let s = status("DDDD-DDDD-DDDD");
    server.set_status(s.clone());
    let (a, mut arx) = join(&name, &s).await;
    let (_b, mut brx) = join(&name, &s).await;
    let peer = Uuid::new_v4();
    let srv = server.clone();
    let ask = tokio::spawn(async move { srv.ask_approval("노트북", peer, false).await });
    let pa = match next(&mut arx).await {
        ServerMsg::Approval(p) => p,
        m => panic!("A got {m:?}"),
    };
    let pb = match next(&mut brx).await {
        ServerMsg::Approval(p) => p,
        m => panic!("B got {m:?}"),
    };
    assert_eq!(pa, pb);
    assert_eq!((pa.name.as_str(), pa.peer_id, pa.replaces, pa.timeout_ms), ("노트북", peer, false, 60_000));
    a.send(ClientMsg::Answer { approval: pa.approval, allow: true });
    assert!(timeout(Duration::from_secs(5), ask).await.unwrap().unwrap());
    assert_eq!(next(&mut brx).await, ServerMsg::ApprovalClosed { approval: pa.approval });
}

#[tokio::test]
async fn approval_without_clients_is_denied_at_once() {
    let name = pipe();
    let (_cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    let t = Instant::now();
    assert!(!server.ask_approval("노트북", Uuid::new_v4(), false).await);
    assert!(t.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn approval_is_denied_at_once_without_a_console_client() {
    let name = pipe();
    let (cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    let s = status("DDDD-EEEE-FFFF");
    server.set_status(s.clone());
    let (_a, mut arx) = join(&name, &s).await;
    // The console is another session: this client (e.g. a user signed in over
    // Remote Desktop or switched away) is never asked.
    cell.store(my_session().wrapping_add(1), Ordering::SeqCst);
    let t = Instant::now();
    assert!(!server.ask_approval("노트북", Uuid::new_v4(), false).await);
    assert!(t.elapsed() < Duration::from_secs(1));
    assert!(timeout(Duration::from_millis(300), arx.recv()).await.is_err(), "no prompt sent");
}

#[tokio::test]
async fn client_disconnect_denies_its_pending_approval() {
    let name = pipe();
    let (_cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    let server = Arc::new(server);
    let s = status("EEEE-EEEE-EEEE");
    server.set_status(s.clone());
    let (a, mut arx) = join(&name, &s).await;
    let srv = server.clone();
    let ask = tokio::spawn(async move { srv.ask_approval("노트북", Uuid::new_v4(), true).await });
    assert!(matches!(next(&mut arx).await, ServerMsg::Approval(_)));
    let t = Instant::now();
    drop(a);
    assert!(!timeout(Duration::from_secs(5), ask).await.unwrap().unwrap());
    assert!(t.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn second_server_on_same_name_fails() {
    let name = pipe();
    let (_cell, c) = console();
    let (_server, _cmds) = ControlServer::bind(&name, c.clone()).unwrap();
    assert_eq!(ControlServer::bind(&name, c.clone()).unwrap_err().kind(), io::ErrorKind::AddrInUse);
}

#[tokio::test]
async fn probe_sees_server() {
    let name = pipe();
    let (_cell, con) = console();
    let (_server, _cmds) = ControlServer::bind(&name, con).unwrap();
    assert!(matches!(probe(&name), PipeProbe::Present));
    assert!(matches!(probe(r"\\.\pipe\remote-test-none"), PipeProbe::Absent));
}

#[tokio::test]
async fn version_mismatch_is_reported() {
    let name = pipe();
    let (_cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    server.set_status(status("FFFF-FFFF-FFFF"));
    let mut raw = open_client(&name).unwrap();
    write_msg(&mut raw, &ClientMsg::Hello { version: 99 }).await.unwrap();
    let first = timeout(Duration::from_secs(5), read_msg::<_, ServerMsg>(&mut raw)).await.unwrap().unwrap();
    assert_eq!(first, Some(ServerMsg::VersionMismatch { server: PROTOCOL_VERSION }));
    let after = timeout(Duration::from_secs(5), read_msg::<_, ServerMsg>(&mut raw)).await.unwrap().unwrap();
    assert_eq!(after, None);
}

/// Version 2 added `HostStatus::auto_accept_code`: a version-1 UI cannot read
/// its status, so it must get the mismatch message instead.
#[tokio::test]
async fn version_1_client_is_told_mismatch() {
    assert_eq!(PROTOCOL_VERSION, 2);
    let name = pipe();
    let (_cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    server.set_status(status("GGGG-GGGG-GGGG"));
    let mut raw = open_client(&name).unwrap();
    write_msg(&mut raw, &ClientMsg::Hello { version: 1 }).await.unwrap();
    let first = timeout(Duration::from_secs(5), read_msg::<_, ServerMsg>(&mut raw)).await.unwrap().unwrap();
    assert_eq!(first, Some(ServerMsg::VersionMismatch { server: PROTOCOL_VERSION }));
}

async fn closes_within(rx: &mut UnboundedReceiver<ServerMsg>, d: Duration) {
    let closed = timeout(d, async {
        while rx.recv().await.is_some() {}
    })
    .await;
    assert!(closed.is_ok(), "client receiver still open");
}

#[tokio::test]
async fn dropping_server_disconnects_clients() {
    let name = pipe();
    let (_cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    let s = status("GGGG-GGGG-GGGG");
    server.set_status(s.clone());
    let (_a, mut arx) = join(&name, &s).await;
    let (_b, mut brx) = join(&name, &s).await;
    drop(server);
    closes_within(&mut arx, Duration::from_secs(1)).await;
    closes_within(&mut brx, Duration::from_secs(1)).await;
    assert!(matches!(probe(&name), PipeProbe::Absent));
}

#[tokio::test]
async fn shutdown_denies_pending_approval_and_disconnects() {
    let name = pipe();
    let (_cell, con) = console();
    let (server, _cmds) = ControlServer::bind(&name, con).unwrap();
    let server = Arc::new(server);
    let s = status("HHHH-HHHH-HHHH");
    server.set_status(s.clone());
    let (_a, mut arx) = join(&name, &s).await;
    let srv = server.clone();
    let ask = tokio::spawn(async move { srv.ask_approval("노트북", Uuid::new_v4(), false).await });
    assert!(matches!(next(&mut arx).await, ServerMsg::Approval(_)));
    server.shutdown();
    assert!(!timeout(Duration::from_secs(1), ask).await.unwrap().unwrap());
    closes_within(&mut arx, Duration::from_secs(1)).await;
}

#[tokio::test]
async fn silent_client_is_dropped_after_hello_timeout() {
    let name = pipe();
    let (_cell, con) = console();
    let (_server, _cmds) = ControlServer::bind(&name, con).unwrap();
    let mut raw = open_client(&name).unwrap();
    let t = Instant::now();
    let got = timeout(Duration::from_secs(8), read_msg::<_, ServerMsg>(&mut raw)).await.unwrap().unwrap();
    assert_eq!(got, None);
    assert!(t.elapsed() >= Duration::from_secs(4));
}

/// A first pipe instance with `sddl` (raw tokio server, no `ControlServer`).
fn raw_server(name: &str, sddl: &str) -> NamedPipeServer {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&HSTRING::from(sddl), SDDL_REVISION_1, &mut sd, None)
            .unwrap();
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let s = ServerOptions::new()
            .first_pipe_instance(true)
            .create_with_security_attributes_raw(name, &mut sa as *mut SECURITY_ATTRIBUTES as *mut std::ffi::c_void)
            .unwrap();
        LocalFree(Some(HLOCAL(sd.0)));
        s
    }
}

#[tokio::test]
async fn interactive_users_get_no_create_instance_right_and_the_client_still_works() {
    // The test user owns the pipes it creates, and `PIPE_SDDL` gives the owner
    // (the SYSTEM agent in real use) everything. Without that ACE the test user is
    // just an interactive user, like the real UI talking to the SYSTEM agent.
    let as_user = PIPE_SDDL.replace("(A;;GA;;;OW)", "");
    assert_ne!(as_user, PIPE_SDDL, "the owner ACE is in PIPE_SDDL");
    let name = pipe();
    let mut server = raw_server(&name, &as_user);
    // GENERIC_WRITE includes FILE_APPEND_DATA = FILE_CREATE_PIPE_INSTANCE: refused,
    // and so is adding an instance (squatting the agent's pipe).
    let err = ClientOptions::new().open(&name).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    let err = ServerOptions::new().create(&name).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    // The real client's access is enough to talk both ways.
    let mut client = open_client(&name).unwrap();
    server.connect().await.unwrap();
    write_msg(&mut client, &ClientMsg::Hello { version: PROTOCOL_VERSION }).await.unwrap();
    let got: Option<ClientMsg> = read_msg(&mut server).await.unwrap();
    assert_eq!(got, Some(ClientMsg::Hello { version: PROTOCOL_VERSION }));
    write_msg(&mut server, &ServerMsg::ApprovalClosed { approval: 7 }).await.unwrap();
    let got: Option<ServerMsg> = read_msg(&mut client).await.unwrap();
    assert_eq!(got, Some(ServerMsg::ApprovalClosed { approval: 7 }));
}

#[tokio::test]
async fn control_server_serves_several_clients_with_the_pipe_sddl() {
    // Further instances need FILE_CREATE_PIPE_INSTANCE: the owner (the agent) has it.
    let name = pipe();
    let (_cell, con) = console();
    let (server, mut cmds) = ControlServer::bind(&name, con).unwrap();
    let s = status("JJJJ-JJJJ-JJJJ");
    server.set_status(s.clone());
    let (a, _arx) = join(&name, &s).await;
    let (b, _brx) = join(&name, &s).await;
    a.send(ClientMsg::RegenerateCode);
    assert_eq!(cmd(&mut cmds).await, HostCommand::RegenerateCode);
    b.send(ClientMsg::Disconnect { session: 2 });
    assert_eq!(cmd(&mut cmds).await, HostCommand::Disconnect(2));
}
