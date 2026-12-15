//! `link::Approver` backed by the UI: the request goes to the UI thread with a
//! oneshot for the answer. `link` applies the 60 s limit (silence = deny); if it
//! gives up first, the dropped receiver makes the dialog's answer a no-op.
use crate::log;
use crate::state::{AppEvent, ApprovalRequest};
use async_trait::async_trait;
use eframe::egui;
use std::sync::mpsc::Sender;
use std::time::Instant;
use tokio::sync::oneshot;
use uuid::Uuid;

pub struct UiApprover {
    pub tx: Sender<AppEvent>,
    pub ctx: egui::Context,
}

#[async_trait]
impl link::Approver for UiApprover {
    async fn approve(&self, peer_name: &str, peer_id: Uuid) -> bool {
        #[cfg(debug_assertions)]
        if std::env::var("REMOTE_AUTO_APPROVE").as_deref() == Ok("1") {
            log!("host: auto-approved '{peer_name}' ({peer_id}) [REMOTE_AUTO_APPROVE]");
            return true;
        }
        log!("host: asking the user to approve '{peer_name}' ({peer_id})");
        let (reply, rx) = oneshot::channel();
        let req = ApprovalRequest {
            name: peer_name.to_string(),
            peer_id,
            replaces: false, // filled in by the UI thread from the store
            deadline: Instant::now() + link::APPROVAL_TIMEOUT,
            reply,
        };
        if self.tx.send(AppEvent::Approval(req)).is_err() {
            return false;
        }
        self.ctx.request_repaint();
        let ok = rx.await.unwrap_or(false);
        log!(
            "host: user {} '{peer_name}'",
            if ok { "approved" } else { "denied" }
        );
        ok
    }
}
