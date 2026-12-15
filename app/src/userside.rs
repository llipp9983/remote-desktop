//! The host's user-side work, done by a process of the signed-in user: saving
//! pushed files to the Desktop and syncing the clipboard. Portable mode runs it
//! in the UI process itself ([`LocalHandler`]); service mode runs it in the
//! user helper (`crate::helper`).
use crate::clipsync::{clip_channels, peer_bits, ClipBridge, ClipOffers, FetchOpener, PeerBits, QuicOpener};
use crate::log;
use clip::Clipboard;
use proto::{ClipMsg, Refusal, StreamKind};
use session::{StreamHandler, Streams};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::sync::Semaphore;
use xfer::{CancellationToken, Duplex, Limits};

/// Receives running at once per session; one more is refused as `Busy`.
pub const MAX_RECEIVES: usize = 4;

/// Where received files go: the user's Desktop. Debug builds: the folder in
/// `REMOTE_DESKTOP_DIR` instead, if set (created if missing).
pub fn desktop_dir() -> io::Result<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("REMOTE_DESKTOP_DIR") {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir)?;
        return Ok(dir);
    }
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    // SAFETY: valid GUID pointer; the returned string is freed below with
    // CoTaskMemFree, as the API requires, after it was copied.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None)
            .map_err(io::Error::from)?;
        let s = p.to_string();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// One host session's user side. Dropping it cancels the receives still
/// running (they delete what they had staged) and stops the clipboard sync.
pub struct UserSide {
    dest: PathBuf,
    slots: Arc<Semaphore>,
    limits: Limits,
    stop: CancellationToken,
    /// This process's clipboard thread (`None`: it could not start).
    clip: Option<Clipboard>,
    /// The session's clipboard sync (a newer clip stream replaces it).
    bridge: Mutex<Option<ClipBridge>>,
    /// Clipboard files offered to the viewer (served to its `Fetch` streams).
    offers: ClipOffers,
    /// This session's sound is being sent (once per session).
    sound: std::sync::atomic::AtomicBool,
}

impl UserSide {
    pub fn new(dest: PathBuf, clip: Option<Clipboard>) -> Arc<UserSide> {
        Arc::new(UserSide {
            dest,
            slots: Arc::new(Semaphore::new(MAX_RECEIVES)),
            limits: Limits::default(),
            stop: CancellationToken::new(),
            clip,
            bridge: Mutex::new(None),
            offers: ClipOffers::default(),
            sound: Default::default(),
        })
    }

    /// Syncs the clipboard with the viewer over these channels (see
    /// [`ClipBridge::start`]), replacing an earlier sync of this session.
    /// Without a clipboard thread the channels are dropped. Must be called
    /// inside the tokio runtime.
    pub fn attach_clip(
        &self,
        to_peer: mpsc::Sender<ClipMsg>,
        from_peer: mpsc::Receiver<ClipMsg>,
        opener: Arc<dyn FetchOpener>,
        peer: PeerBits,
    ) {
        let Some(clip) = &self.clip else {
            return log!("host: no clipboard here; clipboard sync off");
        };
        let mut slot = self.bridge.lock().unwrap();
        // The old sync goes first: its drop clears the offers, which must not
        // undo what the new one publishes.
        drop(slot.take());
        *slot = Some(ClipBridge::start(clip.clone(), to_peer, from_peer, opener, self.offers.clone(), peer));
    }

    /// The viewer's `Clip` stream (portable host): once the viewer's
    /// `Features` are settled, syncs over it. Must be called inside the
    /// tokio runtime.
    pub fn on_clip_stream(self: &Arc<Self>, d: Duplex, streams: Streams) {
        let side = Arc::downgrade(self);
        tokio::spawn(async move {
            let bits = streams
                .wait_peer_features(session::streams::PEER_FEATURES_WAIT)
                .await;
            let Some(side) = side.upgrade() else { return };
            let (to_peer, from_peer) = clip_channels(d);
            side.attach_clip(to_peer, from_peer, Arc::new(QuicOpener(streams)), peer_bits(bits));
        });
    }

    /// Sends this PC's sound to the viewer on the stream `open` gives (once
    /// per session; it stops with the session). Must be called inside the
    /// tokio runtime.
    pub fn send_sound<F>(&self, open: F)
    where
        F: std::future::Future<Output = io::Result<Duplex>> + Send + 'static,
    {
        if !self.sound.swap(true, std::sync::atomic::Ordering::AcqRel) {
            crate::sound::send(open, self.stop.child_token());
        }
    }

    /// A `Fetch` stream from the viewer (it pastes files copied here):
    /// answered from this session's current clipboard offer only. Must be
    /// called inside the tokio runtime.
    pub fn on_fetch(&self, d: Duplex) {
        self.offers.serve(d);
    }

    /// A `Push` stream from the viewer: received into the destination folder if
    /// fewer than [`MAX_RECEIVES`] are running, otherwise refused as `Busy`.
    /// Must be called inside the tokio runtime.
    pub fn on_push(self: &Arc<Self>, d: Duplex) {
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            log!("host: push refused: {MAX_RECEIVES} receives already running");
            tokio::spawn(xfer::refuse_push(d, Refusal::Busy));
            return;
        };
        // The task holds no `Arc<UserSide>`, so dropping the side cancels it.
        let (dest, limits, cancel) = (
            self.dest.clone(),
            self.limits.clone(),
            self.stop.child_token(),
        );
        tokio::spawn(async move {
            match xfer::receive_push(&dest, d, &limits, &cancel).await {
                Ok(saved) => log!("host: received {saved:?} into {}", dest.display()),
                Err(e) => log!("host: receive failed: {e}"),
            }
            drop(permit);
        });
    }
}

impl UserSide {
    /// Cancels every running receive and waits (at most `limit`) until all of
    /// them have finished their cleanup (staging folders deleted). `true` if
    /// they all did. For a process about to exit: dropping alone cancels, but
    /// does not wait.
    pub async fn finish(&self, limit: std::time::Duration) -> bool {
        self.stop.cancel();
        let all = self.slots.acquire_many(MAX_RECEIVES as u32);
        matches!(tokio::time::timeout(limit, all).await, Ok(Ok(_)))
    }
}

impl Drop for UserSide {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// The portable host's stream handler: pushes are saved and the clipboard is
/// synced by this process.
pub struct LocalHandler(pub Arc<UserSide>);

impl StreamHandler for LocalHandler {
    fn on_session(&self, streams: Streams) {
        let side = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            let bits = streams
                .wait_peer_features(session::streams::PEER_FEATURES_WAIT)
                .await;
            let Some(side) = side.upgrade() else { return };
            if bits & proto::features::AUDIO != 0 {
                side.send_sound(async move {
                    let (send, recv) = streams
                        .open(StreamKind::Audio)
                        .await
                        .map_err(|e| io::Error::other(e.to_string()))?;
                    Ok(xfer::quic::duplex_of(send, recv))
                });
            }
        });
    }

    fn on_stream(
        &self,
        kind: StreamKind,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        streams: Streams,
    ) {
        match kind {
            StreamKind::Push => self.0.on_push(xfer::quic::duplex_of(send, recv)),
            StreamKind::Clip => self.0.on_clip_stream(xfer::quic::duplex_of(send, recv), streams),
            StreamKind::Fetch => self.0.on_fetch(xfer::quic::duplex_of(send, recv)),
            // Sound goes host -> viewer only: dropping the stream ends it.
            StreamKind::Audio => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::PushMsg;
    use std::time::Duration;
    use xfer::{plan_push, read_msg, send_push, write_msg, Progress, PushError, MAX_MSG};

    /// Two `Duplex`es wired to each other.
    fn pair() -> (Duplex, Duplex) {
        let (a_w, b_r) = tokio::io::duplex(64 * 1024);
        let (b_w, a_r) = tokio::io::duplex(64 * 1024);
        (
            Duplex {
                send: Box::new(a_w),
                recv: Box::new(a_r),
            },
            Duplex {
                send: Box::new(b_w),
                recv: Box::new(b_r),
            },
        )
    }

    /// Pushes `file` to `side`; the sender's outcome.
    async fn push_one(
        side: &Arc<UserSide>,
        file: &std::path::Path,
    ) -> Result<Vec<String>, PushError> {
        let plan = plan_push(&[file.to_path_buf()], &Limits::default()).unwrap();
        let (viewer, host) = pair();
        side.on_push(host);
        send_push(
            &plan,
            viewer,
            &Progress::default(),
            &CancellationToken::new(),
        )
        .await
    }

    #[tokio::test]
    async fn fifth_concurrent_push_is_busy() {
        let src = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let file = src.path().join("a.txt");
        std::fs::write(&file, "hello").unwrap();
        let side = UserSide::new(dest.path().to_path_buf(), None);

        // Four receives stalled after `Begin` -> `Accept`.
        let mut stalled = Vec::new();
        for _ in 0..MAX_RECEIVES {
            let (mut viewer, host) = pair();
            side.on_push(host);
            write_msg(
                &mut viewer.send,
                &PushMsg::Begin {
                    entries: 1,
                    total_bytes: 5,
                },
            )
            .await
            .unwrap();
            let m = read_msg::<PushMsg>(&mut viewer.recv, MAX_MSG)
                .await
                .unwrap();
            assert_eq!(m, Some(PushMsg::Accept));
            stalled.push(viewer);
        }
        assert_eq!(
            push_one(&side, &file).await,
            Err(PushError::Refused(Refusal::Busy))
        );

        // One sender gives up (drops without a clean end): its slot frees up.
        drop(stalled.pop());
        let mut got = push_one(&side, &file).await;
        for _ in 0..100 {
            if got != Err(PushError::Refused(Refusal::Busy)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            got = push_one(&side, &file).await;
        }
        assert_eq!(got, Ok(vec!["a.txt".to_string()]));
        assert_eq!(
            std::fs::read_to_string(dest.path().join("a.txt")).unwrap(),
            "hello"
        );
    }

    #[tokio::test]
    async fn dropping_the_side_cancels_receives() {
        let dest = tempfile::tempdir().unwrap();
        let side = UserSide::new(dest.path().to_path_buf(), None);
        let (mut viewer, host) = pair();
        side.on_push(host);
        write_msg(
            &mut viewer.send,
            &PushMsg::Begin {
                entries: 1,
                total_bytes: 5,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            read_msg::<PushMsg>(&mut viewer.recv, MAX_MSG)
                .await
                .unwrap(),
            Some(PushMsg::Accept)
        );
        drop(side);
        // The receive gives up without an answer and deletes its staging folder.
        assert_eq!(
            read_msg::<PushMsg>(&mut viewer.recv, MAX_MSG)
                .await
                .unwrap(),
            None
        );
        for _ in 0..100 {
            if std::fs::read_dir(dest.path()).unwrap().next().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(std::fs::read_dir(dest.path()).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn finish_cancels_receives_and_waits_for_their_cleanup() {
        let dest = tempfile::tempdir().unwrap();
        let side = UserSide::new(dest.path().to_path_buf(), None);
        let (mut viewer, host) = pair();
        side.on_push(host);
        write_msg(
            &mut viewer.send,
            &PushMsg::Begin {
                entries: 1,
                total_bytes: 100,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            read_msg::<PushMsg>(&mut viewer.recv, MAX_MSG)
                .await
                .unwrap(),
            Some(PushMsg::Accept)
        );
        let entry = proto::EntryHeader {
            path: "a.bin".into(),
            dir: false,
            size: 100,
            mtime_ms: 0,
        };
        write_msg(&mut viewer.send, &PushMsg::Entry(entry))
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut viewer.send, &[7u8; 10])
            .await
            .unwrap();
        for _ in 0..100 {
            if std::fs::read_dir(dest.path()).unwrap().next().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            std::fs::read_dir(dest.path()).unwrap().next().is_some(),
            "no staging folder"
        );
        // The sender is still there: only the cancel ends the receive.
        assert!(side.finish(Duration::from_secs(3)).await);
        assert!(
            std::fs::read_dir(dest.path()).unwrap().next().is_none(),
            "staging left behind"
        );
        drop(viewer);
    }

    struct NoOpener;
    impl FetchOpener for NoOpener {
        fn open_fetch(&self) -> crate::clipsync::BoxFuture<io::Result<Duplex>> {
            Box::pin(async { Err(io::ErrorKind::Unsupported.into()) })
        }
    }

    #[tokio::test]
    async fn clip_without_a_clipboard_lets_the_channels_go() {
        let dest = tempfile::tempdir().unwrap();
        let side = UserSide::new(dest.path().to_path_buf(), None);
        let (to_peer, mut out) = mpsc::channel(4);
        let (into, from_peer) = mpsc::channel(4);
        side.attach_clip(to_peer, from_peer, Arc::new(NoOpener), peer_bits(proto::features::ALL));
        // Both channels are dropped: nothing will ever come out, nothing goes in.
        assert_eq!(out.recv().await, None);
        assert!(into.send(ClipMsg::Text("a".into())).await.is_err());
    }

    #[test]
    fn desktop_dir_exists() {
        let d = desktop_dir().unwrap();
        assert!(d.is_dir(), "{}", d.display());
    }
}
