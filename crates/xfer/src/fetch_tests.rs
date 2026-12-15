use super::*;
use proto::FetchMsg;
use std::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Two `Duplex`es wired to each other.
fn pair() -> (Duplex, Duplex) {
    let (a_w, b_r) = tokio::io::duplex(64 * 1024);
    let (b_w, a_r) = tokio::io::duplex(64 * 1024);
    (Duplex { send: Box::new(a_w), recv: Box::new(a_r) }, Duplex { send: Box::new(b_w), recv: Box::new(b_r) })
}

/// Serves one request of `offer` on a fresh pair; returns the asker's end.
fn served(offer: Option<Arc<Offer>>) -> Duplex {
    let (asker, owner) = pair();
    tokio::spawn(serve_fetch(owner, move || offer.clone()));
    asker
}

fn tree() -> (tempfile::TempDir, Vec<PathBuf>, Vec<u8>) {
    let t = tempfile::tempdir().unwrap();
    let pics = t.path().join("사진");
    fs::create_dir(&pics).unwrap();
    let big: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    fs::write(pics.join("a.jpg"), &big).unwrap();
    fs::write(pics.join("b.jpg"), b"bb").unwrap();
    fs::write(t.path().join("memo.txt"), b"memo").unwrap();
    let roots = vec![pics, t.path().join("memo.txt")];
    (t, roots, big)
}

async fn read_all(mut r: BoxRead) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    r.read_to_end(&mut v).await?;
    Ok(v)
}

#[tokio::test]
async fn manifest_then_file() {
    let (_t, roots, big) = tree();
    let offer = Some(Arc::new(Offer::new(5, roots)));
    let list = fetch_manifest(served(offer.clone()), 5).await.unwrap();
    let paths: Vec<&str> = list.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["사진", "사진/a.jpg", "사진/b.jpg", "memo.txt"]);
    assert!(list[0].dir);
    assert_eq!(list[1].size, 1024 * 1024);

    let (size, r) = fetch_file(served(offer.clone()), 5, 1).await.unwrap();
    assert_eq!(size, 1024 * 1024);
    assert_eq!(read_all(r).await.unwrap(), big);
    let (size, r) = fetch_file(served(offer), 5, 3).await.unwrap();
    assert_eq!(size, 4);
    assert_eq!(read_all(r).await.unwrap(), b"memo");
}

#[tokio::test]
async fn stale_offer_is_gone() {
    let (_t, roots, _) = tree();
    let offer = Some(Arc::new(Offer::new(6, roots)));
    let e = fetch_manifest(served(offer.clone()), 5).await.unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    let e = fetch_file(served(offer.clone()), 5, 1).await.err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    let e = fetch_file(served(offer.clone()), 6, 99).await.err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    // A folder has no bytes.
    let e = fetch_file(served(offer), 6, 0).await.err().unwrap();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    // No offer at all.
    let e = fetch_manifest(served(None), 6).await.unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
}

#[tokio::test]
async fn file_request_before_manifest_still_works() {
    // Each request is its own stream: the list is walked on first use.
    let (_t, roots, _) = tree();
    let offer = Some(Arc::new(Offer::new(1, roots)));
    let (size, r) = fetch_file(served(offer), 1, 2).await.unwrap();
    assert_eq!(size, 2);
    assert_eq!(read_all(r).await.unwrap(), b"bb");
}

#[tokio::test]
async fn early_eof_is_error() {
    let (asker, mut owner) = pair();
    tokio::spawn(async move {
        let m = read_msg::<FetchMsg>(&mut owner.recv, MAX_MSG).await.unwrap();
        assert_eq!(m, Some(FetchMsg::File { offer: 1, index: 0 }));
        write_msg(&mut owner.send, &FetchMsg::FileIs { size: 10 }).await.unwrap();
        owner.send.write_all(b"abcd").await.unwrap();
        owner.send.shutdown().await.unwrap();
    });
    let (size, r) = fetch_file(asker, 1, 0).await.unwrap();
    assert_eq!(size, 10);
    assert_eq!(read_all(r).await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn reader_stops_at_the_declared_size() {
    let (asker, mut owner) = pair();
    tokio::spawn(async move {
        _ = read_msg::<FetchMsg>(&mut owner.recv, MAX_MSG).await;
        write_msg(&mut owner.send, &FetchMsg::FileIs { size: 3 }).await.unwrap();
        owner.send.write_all(b"abcdef").await.unwrap();
        // Keep the stream open: the reader must not wait for more.
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    let (_, r) = fetch_file(asker, 1, 0).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), read_all(r)).await.unwrap().unwrap();
    assert_eq!(got, b"abc");
}

#[tokio::test]
async fn reader_lets_go_of_the_stream_at_the_end() {
    let (asker, mut owner) = pair();
    let peer = tokio::spawn(async move {
        _ = read_msg::<FetchMsg>(&mut owner.recv, MAX_MSG).await;
        write_msg(&mut owner.send, &FetchMsg::FileIs { size: 3 }).await.unwrap();
        // Writes until the reader lets go of the stream.
        let junk = vec![0u8; 4096];
        while owner.send.write_all(&junk).await.is_ok() {}
    });
    let (_, mut r) = fetch_file(asker, 1, 0).await.unwrap();
    let mut got = Vec::new();
    r.read_to_end(&mut got).await.unwrap();
    assert_eq!(got.len(), 3);
    // Still holding the reader: the stream is released all the same.
    tokio::time::timeout(Duration::from_secs(5), peer).await.expect("stream still held").unwrap();
    assert_eq!(r.read(&mut [0u8; 8]).await.unwrap(), 0);
    drop(r);
}

#[tokio::test]
async fn shrunken_file_cuts_the_stream() {
    let (_t, roots, _) = tree();
    let offer = Arc::new(Offer::new(2, roots.clone()));
    // Walk now (size 1 MiB), then the file shrinks.
    fetch_manifest(served(Some(offer.clone())), 2).await.unwrap();
    fs::write(roots[0].join("a.jpg"), b"short").unwrap();
    let (size, r) = fetch_file(served(Some(offer)), 2, 1).await.unwrap();
    assert_eq!(size, 1024 * 1024);
    assert_eq!(read_all(r).await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn bad_request_gets_nothing() {
    // An answer-type message as a request: closed without an answer.
    let mut asker = served(None);
    write_msg(&mut asker.send, &FetchMsg::Gone).await.unwrap();
    let got = read_msg::<FetchMsg>(&mut asker.recv, MAX_MSG).await;
    assert!(matches!(got, Ok(None) | Err(_)), "{got:?}");
}

#[tokio::test]
async fn walk_does_not_follow_links() {
    let t = tempfile::tempdir().unwrap();
    let f = t.path().join("f");
    fs::create_dir(&f).unwrap();
    fs::write(f.join("a.txt"), "a").unwrap();
    fs::create_dir(t.path().join("target")).unwrap();
    fs::write(t.path().join("target").join("secret"), "s").unwrap();
    // mklink /J needs no privilege.
    let ok = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(f.join("junc"))
        .arg(t.path().join("target"))
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("junction could not be made; test skipped");
        return;
    }
    let offer = Some(Arc::new(Offer::new(3, vec![f.clone(), f.join("junc")])));
    let list = fetch_manifest(served(offer), 3).await.unwrap();
    let paths: Vec<&str> = list.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["f", "f/a.txt"]);
}

#[tokio::test]
async fn idle_reader_times_out() {
    let (w, r) = tokio::io::duplex(64);
    let mut r = with_idle_timeout(Box::new(r), Duration::from_millis(200));
    let mut w = w;
    w.write_all(b"x").await.unwrap();
    let mut b = [0u8; 4];
    assert_eq!(r.read(&mut b).await.unwrap(), 1);
    let e = r.read(&mut b).await.unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    drop(w);
}

#[test]
fn listed_file_opens_and_is_the_same_file() {
    let t = tempfile::tempdir().unwrap();
    let a = t.path().join("a.txt");
    fs::write(&a, "a").unwrap();
    let f = open_listed(&a).unwrap();
    assert_eq!(file_id(&f).unwrap(), file_id(&fs::File::open(&a).unwrap()).unwrap());
    let b = t.path().join("b.txt");
    fs::write(&b, "b").unwrap();
    assert_ne!(file_id(&f).unwrap(), file_id(&fs::File::open(&b).unwrap()).unwrap());
    // A folder is not served.
    assert!(open_listed(t.path()).is_err());
}
