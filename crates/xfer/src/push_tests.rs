use super::*;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use proto::{EntryHeader, PushMsg, Refusal};
use tokio::io::AsyncWriteExt;

use crate::wire::{read_msg, write_msg, MAX_MSG};
use crate::Limits;

/// Two `Duplex`es wired to each other.
fn pair() -> (Duplex, Duplex) {
    let (a_w, b_r) = tokio::io::duplex(64 * 1024);
    let (b_w, a_r) = tokio::io::duplex(64 * 1024);
    (Duplex { send: Box::new(a_w), recv: Box::new(a_r) }, Duplex { send: Box::new(b_w), recv: Box::new(b_r) })
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn random_bytes(n: usize) -> Vec<u8> {
    (0..n).map(|_| rand::random::<u8>()).collect()
}

fn big_file(path: &Path, len: u64) {
    fs::File::create(path).unwrap().set_len(len).unwrap();
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// Cancels `token` once `progress.done` passes `at` (checked every poll round).
async fn cancel_after(progress: &Progress, at: u64, token: &CancellationToken) {
    while progress.done.load(Ordering::Relaxed) <= at {
        tokio::task::yield_now().await;
    }
    token.cancel();
}

/// `send_push` with its own progress and no cancel.
async fn send(plan: &PushPlan, d: Duplex) -> Result<Vec<String>, PushError> {
    send_push(plan, d, &Progress::default(), &CancellationToken::new()).await
}

/// `receive_push` with no cancel.
async fn recv(dest: &Path, d: Duplex, limits: Limits) -> Result<Vec<String>, PushError> {
    receive_push(dest, d, &limits, &CancellationToken::new()).await
}

#[test]
fn messages_match_plan() {
    let t = |e: PushError| e.to_string();
    assert_eq!(t(PushError::Refused(Refusal::NoUser)), "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다");
    assert_eq!(t(PushError::Refused(Refusal::Busy)), "상대 PC가 다른 파일을 받는 중입니다. 잠시 후 다시 보내세요");
    assert_eq!(t(PushError::Refused(Refusal::DiskFull)), "상대 PC의 디스크 공간이 부족합니다");
    assert_eq!(t(PushError::Save(Refusal::DiskFull)), "상대 PC의 디스크 공간이 부족합니다");
    assert_eq!(t(PushError::Refused(Refusal::BadName)), "받을 수 없는 이름의 파일이 있습니다");
    assert_eq!(t(PushError::Save(Refusal::BadName)), "받을 수 없는 이름의 파일이 있습니다");
    assert_eq!(t(PushError::Refused(Refusal::TooMany)), "파일이 너무 많습니다 (최대 100,000개)");
    assert_eq!(t(PushError::Refused(Refusal::SaveFailed)), "상대 PC에서 파일을 저장하지 못했습니다");
    assert_eq!(t(PushError::Save(Refusal::SaveFailed)), "상대 PC에서 파일을 저장하지 못했습니다");
    assert_eq!(t(PushError::Cancelled), "취소했습니다");
    assert_eq!(t(PushError::PeerCancelled), "상대 PC에서 받기를 취소했습니다");
    assert_eq!(t(PushError::Read("a/b.txt".into())), "파일을 읽지 못했습니다: a/b.txt");
    assert_eq!(t(PushError::Connection), "연결이 끊어졌습니다");
    assert_eq!(t(PushError::Protocol), "상대 PC와 주고받는 중 오류가 났습니다");
}

#[tokio::test]
async fn push_folder_and_files_roundtrip() {
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    let photos = src.path().join("사진");
    fs::create_dir_all(photos.join("빈폴더")).unwrap();
    let jpg = random_bytes(300 * 1024);
    fs::write(photos.join("a.jpg"), &jpg).unwrap();
    let old = UNIX_EPOCH + Duration::from_millis(1_500_000_000_789);
    fs::File::options().write(true).open(photos.join("a.jpg")).unwrap().set_modified(old).unwrap();
    fs::write(src.path().join("memo.txt"), "").unwrap();
    fs::write(dest.path().join("memo.txt"), "already here").unwrap();

    let plan = plan_push(&[photos.clone(), src.path().join("memo.txt")], &Limits::default()).unwrap();
    assert_eq!(plan.total_bytes, 300 * 1024);
    assert_eq!(plan.label, "사진 외 1개");
    let (a, b) = pair();
    let progress = Progress::default();
    let no_cancel = CancellationToken::new();
    let (sent, got) = tokio::join!(
        send_push(&plan, a, &progress, &no_cancel),
        recv(dest.path(), b, Limits::default()),
    );
    assert_eq!(sent.unwrap(), ["사진", "memo (1).txt"]);
    assert_eq!(got.unwrap(), ["사진", "memo (1).txt"]);
    assert_eq!(names(dest.path()), ["memo (1).txt", "memo.txt", "사진"]);
    assert_eq!(fs::read(dest.path().join("사진").join("a.jpg")).unwrap(), jpg);
    assert!(dest.path().join("사진").join("빈폴더").is_dir());
    assert_eq!(fs::read_to_string(dest.path().join("memo.txt")).unwrap(), "already here");
    assert_eq!(fs::metadata(dest.path().join("memo (1).txt")).unwrap().len(), 0);
    let got_mtime = fs::metadata(dest.path().join("사진").join("a.jpg")).unwrap().modified().unwrap();
    assert_eq!(secs(got_mtime), secs(old));
    let memo_src = fs::metadata(src.path().join("memo.txt")).unwrap().modified().unwrap();
    let memo_got = fs::metadata(dest.path().join("memo (1).txt")).unwrap().modified().unwrap();
    assert_eq!(secs(memo_got), secs(memo_src));
    assert_eq!(progress.done.load(Ordering::Relaxed), plan.total_bytes);
    assert_eq!(progress.total.load(Ordering::Relaxed), plan.total_bytes);
}

#[tokio::test]
async fn label_for_many() {
    let t = tempfile::tempdir().unwrap();
    fs::write(t.path().join("a.txt"), "a").unwrap();
    fs::write(t.path().join("b.txt"), "bb").unwrap();
    fs::create_dir(t.path().join("c")).unwrap();
    fs::write(t.path().join("c").join("d.txt"), "ddd").unwrap();
    let roots = [t.path().join("a.txt"), t.path().join("b.txt"), t.path().join("c")];
    let plan = plan_push(&roots, &Limits::default()).unwrap();
    assert_eq!(plan.label, "a.txt 외 2개");
    assert_eq!(plan.total_bytes, 6);
    assert_eq!(plan.entries.len(), 4);
    assert_eq!(plan_push(&roots[2..], &Limits::default()).unwrap().label, "c");
}

#[tokio::test]
async fn plan_errors_are_clear() {
    let t = tempfile::tempdir().unwrap();
    // Nothing to send: no empty push is started.
    assert!(matches!(plan_push(&[], &Limits::default()), Err(PushError::Read(_))));
    // A root that cannot be read.
    let e = plan_push(&[t.path().join("없음.txt")], &Limits::default()).unwrap_err();
    assert_eq!(e.to_string(), "파일을 읽지 못했습니다: 없음.txt");
    // Too many entries: the same words the receiver would use.
    let f = t.path().join("f");
    fs::create_dir(&f).unwrap();
    fs::write(f.join("1"), "").unwrap();
    let e = plan_push(&[f], &Limits { max_entries: 1, ..Limits::default() }).unwrap_err();
    assert_eq!(e, PushError::Refused(Refusal::TooMany));
}

#[tokio::test]
async fn plan_of_only_links_is_an_error() {
    let t = tempfile::tempdir().unwrap();
    fs::create_dir(t.path().join("target")).unwrap();
    let ok = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(t.path().join("junc"))
        .arg(t.path().join("target"))
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("junction could not be made; test skipped");
        return;
    }
    let e = plan_push(&[t.path().join("junc")], &Limits::default()).unwrap_err();
    assert_eq!(e.to_string(), "파일을 읽지 못했습니다: junc");
}

#[tokio::test]
async fn sender_cancel_leaves_nothing() {
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    big_file(&src.path().join("big.bin"), 20 << 20);
    let plan = plan_push(&[src.path().join("big.bin")], &Limits::default()).unwrap();
    let (a, b) = pair();
    let progress = Progress::default();
    let cancel = CancellationToken::new();
    let (sent, got, ()) = tokio::join!(
        send_push(&plan, a, &progress, &cancel),
        recv(dest.path(), b, Limits::default()),
        cancel_after(&progress, 1 << 20, &cancel),
    );
    assert_eq!(sent.unwrap_err(), PushError::Cancelled);
    assert_eq!(got.unwrap_err(), PushError::PeerCancelled);
    assert!(names(dest.path()).is_empty());
}

#[tokio::test]
async fn receiver_cancel_reaches_sender() {
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    big_file(&src.path().join("big.bin"), 20 << 20);
    let plan = plan_push(&[src.path().join("big.bin")], &Limits::default()).unwrap();
    let (a, b) = pair();
    let progress = Progress::default();
    let cancel = CancellationToken::new();
    let no_cancel = CancellationToken::new();
    let limits = Limits::default();
    let (sent, got, ()) = tokio::join!(
        send_push(&plan, a, &progress, &no_cancel),
        receive_push(dest.path(), b, &limits, &cancel),
        cancel_after(&progress, 1 << 20, &cancel),
    );
    assert_eq!(got.unwrap_err(), PushError::Cancelled);
    let sent = sent.unwrap_err();
    assert!(matches!(sent, PushError::PeerCancelled | PushError::Connection), "{sent:?}");
    assert!(names(dest.path()).is_empty());
}

#[tokio::test]
async fn disk_full_refused_up_front() {
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    big_file(&src.path().join("two.bin"), 2 << 20);
    let plan = plan_push(&[src.path().join("two.bin")], &Limits::default()).unwrap();
    let limits = Limits { free_bytes_override: Some(1 << 20), ..Limits::default() };
    let (a, b) = pair();
    let (sent, got) = tokio::join!(
        send(&plan, a),
        recv(dest.path(), b, limits),
    );
    let sent = sent.unwrap_err();
    assert_eq!(sent, PushError::Refused(Refusal::DiskFull));
    assert_eq!(sent.to_string(), "상대 PC의 디스크 공간이 부족합니다");
    assert_eq!(got.unwrap_err(), PushError::Refused(Refusal::DiskFull));
    assert!(names(dest.path()).is_empty());
}

fn file(path: &str) -> EntryHeader {
    EntryHeader { path: path.into(), dir: false, size: 0, mtime_ms: 0 }
}

fn dir(path: &str) -> EntryHeader {
    EntryHeader { path: path.into(), dir: true, size: 0, mtime_ms: 0 }
}

/// Plays a hand-written sender: Begin, expects Accept, sends `entries`
/// (empty files), returns the receiver's next answer.
async fn hostile_send(mut d: Duplex, entries: Vec<EntryHeader>, total_bytes: u64) -> Option<PushMsg> {
    write_msg(&mut d.send, &PushMsg::Begin { entries: entries.len() as u32, total_bytes }).await.unwrap();
    assert_eq!(read_msg::<PushMsg>(&mut d.recv, MAX_MSG).await.unwrap(), Some(PushMsg::Accept));
    for e in entries {
        if write_msg(&mut d.send, &PushMsg::Entry(e)).await.is_err() {
            break;
        }
    }
    read_msg::<PushMsg>(&mut d.recv, MAX_MSG).await.unwrap_or(None)
}

#[tokio::test]
async fn hostile_entries_rejected() {
    let cases: Vec<Vec<EntryHeader>> = vec![
        vec![file("../x")],
        vec![file("a/b.txt")],
        vec![dir("d"), dir("d")],
        vec![dir("d"), file("D")],
        vec![file("C:/x")],
        vec![file("f"), file("f/g")],
        vec![dir("ok"), file("ok/x"), file("ok/../../x")],
    ];
    for entries in cases {
        let dest = tempfile::tempdir().unwrap();
        let (a, b) = pair();
        let label = format!("{entries:?}");
        let (answer, got) = tokio::join!(
            hostile_send(a, entries, 0),
            recv(dest.path(), b, Limits::default()),
        );
        assert_eq!(answer, Some(PushMsg::Failed(Refusal::BadName)), "{label}");
        assert_eq!(got.unwrap_err(), PushError::Save(Refusal::BadName), "{label}");
        assert!(names(dest.path()).is_empty(), "{label}");
    }
}

#[tokio::test]
async fn bytes_beyond_declared_total_are_a_protocol_error() {
    let dest = tempfile::tempdir().unwrap();
    let (mut a, b) = pair();
    let sender = async move {
        write_msg(&mut a.send, &PushMsg::Begin { entries: 1, total_bytes: 3 }).await.unwrap();
        assert_eq!(read_msg::<PushMsg>(&mut a.recv, MAX_MSG).await.unwrap(), Some(PushMsg::Accept));
        let big = EntryHeader { path: "x".into(), dir: false, size: 1 << 30, mtime_ms: 0 };
        write_msg(&mut a.send, &PushMsg::Entry(big)).await.unwrap();
        _ = a.send.write_all(&[0; 1024]).await;
        a
    };
    let (_a, got) =
        tokio::join!(sender, recv(dest.path(), b, Limits::default()));
    assert_eq!(got.unwrap_err(), PushError::Protocol);
    assert!(names(dest.path()).is_empty());
}

#[tokio::test]
async fn too_many_refused() {
    let dest = tempfile::tempdir().unwrap();
    let (mut a, b) = pair();
    let sender = async move {
        write_msg(&mut a.send, &PushMsg::Begin { entries: 100_001, total_bytes: 0 }).await.unwrap();
        read_msg::<PushMsg>(&mut a.recv, MAX_MSG).await.unwrap()
    };
    let (answer, got) =
        tokio::join!(sender, recv(dest.path(), b, Limits::default()));
    assert_eq!(answer, Some(PushMsg::Reject(Refusal::TooMany)));
    assert_eq!(got.unwrap_err(), PushError::Refused(Refusal::TooMany));
    assert!(names(dest.path()).is_empty());
}

#[tokio::test]
async fn refuse_push_message() {
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("a.txt"), "a").unwrap();
    let plan = plan_push(&[src.path().join("a.txt")], &Limits::default()).unwrap();
    let (a, b) = pair();
    let (sent, ()) = tokio::join!(
        send(&plan, a),
        refuse_push(b, Refusal::NoUser),
    );
    let e = sent.unwrap_err();
    assert_eq!(e, PushError::Refused(Refusal::NoUser));
    assert_eq!(e.to_string(), "상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다");
}

#[tokio::test]
async fn refuse_before_begin_is_still_read() {
    // The refusal is written and the stream ended before the sender wrote Begin.
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("a.txt"), "a").unwrap();
    let plan = plan_push(&[src.path().join("a.txt")], &Limits::default()).unwrap();
    let (a, b) = pair();
    refuse_push(b, Refusal::Busy).await;
    let e = send(&plan, a).await.unwrap_err();
    assert_eq!(e, PushError::Refused(Refusal::Busy));
}

#[tokio::test]
async fn file_gone_at_send_time_fails_the_push() {
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    fs::create_dir(src.path().join("d")).unwrap();
    fs::write(src.path().join("d").join("a.txt"), "aaaa").unwrap();
    fs::write(src.path().join("d").join("b.txt"), "bbbb").unwrap();
    let plan = plan_push(&[src.path().join("d")], &Limits::default()).unwrap();
    fs::remove_file(src.path().join("d").join("b.txt")).unwrap();
    let (a, b) = pair();
    let (sent, got) = tokio::join!(
        send(&plan, a),
        recv(dest.path(), b, Limits::default()),
    );
    let e = sent.unwrap_err();
    assert_eq!(e, PushError::Read("d/b.txt".into()));
    assert_eq!(e.to_string(), "파일을 읽지 못했습니다: d/b.txt");
    assert_eq!(got.unwrap_err(), PushError::PeerCancelled);
    assert!(names(dest.path()).is_empty());
}

#[tokio::test]
async fn file_shorter_than_planned_fails_the_push() {
    let src = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir().unwrap();
    fs::write(src.path().join("s.bin"), vec![1u8; 1000]).unwrap();
    let plan = plan_push(&[src.path().join("s.bin")], &Limits::default()).unwrap();
    fs::write(src.path().join("s.bin"), vec![1u8; 10]).unwrap();
    let (a, b) = pair();
    let (sent, got) = tokio::join!(
        send(&plan, a),
        recv(dest.path(), b, Limits::default()),
    );
    assert_eq!(sent.unwrap_err(), PushError::Read("s.bin".into()));
    assert_eq!(got.unwrap_err(), PushError::PeerCancelled);
    assert!(names(dest.path()).is_empty());
}

#[test]
fn free_space_query_works_with_or_without_trailing_separator() {
    let t = tempfile::tempdir().unwrap();
    let l = Limits::default();
    assert!(super::free_bytes(t.path(), &l).unwrap() > 0);
    let trailing = PathBuf::from(format!("{}\\", t.path().display()));
    assert!(super::free_bytes(&trailing, &l).unwrap() > 0);
    assert!(super::free_bytes(&t.path().join("missing"), &l).is_err());
}

#[tokio::test]
async fn unknown_free_space_does_not_refuse() {
    // A destination whose free space cannot be read: not refused up front
    // (it then fails to create the staging folder there instead).
    let t = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    fs::write(src.path().join("a.txt"), "a").unwrap();
    let plan = plan_push(&[src.path().join("a.txt")], &Limits::default()).unwrap();
    let missing = t.path().join("missing");
    let (a, b) = pair();
    let (sent, got) = tokio::join!(send(&plan, a), recv(&missing, b, Limits::default()));
    assert_eq!(got.unwrap_err(), PushError::Refused(Refusal::SaveFailed));
    assert_eq!(sent.unwrap_err(), PushError::Refused(Refusal::SaveFailed));
}
