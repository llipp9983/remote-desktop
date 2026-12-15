//! The viewer's send list (pure: no UI, no I/O): one push runs at a time, the
//! rest wait; finished and cancelled rows fade after a few seconds, failed rows
//! stay until dismissed. [`Row`] is what the progress panel shows.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use xfer::{fmt_bytes, CancellationToken, Progress, PushError, SpeedMeter};

/// A running send that has not begun sending yet (listing the files, opening
/// its stream). Controller-added wording.
const PREPARING: &str = "준비 중…";

/// How long a finished or cancelled row stays in the panel.
const FADE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    Waiting,
    Running,
    Done {
        saved: Vec<String>,
    },
    /// The error text shown to the user.
    Failed(String),
    Cancelled,
}

pub struct Job {
    pub id: u64,
    pub label: String,
    pub state: JobState,
    pub progress: Arc<Progress>,
    pub cancel: CancellationToken,
    /// Set by the send's task once it begins sending (planned, stream open).
    pub started: Arc<AtomicBool>,
    speed: SpeedMeter,
    pub ended_at: Option<Instant>,
}

/// One line of the progress panel.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub id: u64,
    pub text: String,
    /// Progress bar fill (running rows only).
    pub fraction: Option<f32>,
    pub can_cancel: bool,
    pub can_dismiss: bool,
}

#[derive(Default)]
pub struct Transfers {
    jobs: Vec<Job>,
    next_id: u64,
}

/// The list label of what `paths` would send: the first name, or
/// `"{first} 외 {n-1}개"` (the same words as `xfer::PushPlan::label`).
pub fn label_of(paths: &[PathBuf]) -> String {
    let name = |p: &PathBuf| {
        let clean: PathBuf = p.components().collect();
        clean
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.display().to_string())
    };
    match paths {
        [] => String::new(),
        [one] => name(one),
        [first, rest @ ..] => format!("{} 외 {}개", name(first), rest.len()),
    }
}

impl Transfers {
    /// Adds a send: `Running` if nothing else is running or waiting, otherwise
    /// `Waiting`. Returns its id, progress and cancel token.
    pub fn add(&mut self, label: String) -> (u64, Arc<Progress>, CancellationToken) {
        self.next_id += 1;
        let busy = self
            .jobs
            .iter()
            .any(|j| matches!(j.state, JobState::Running | JobState::Waiting));
        let job = Job {
            id: self.next_id,
            label,
            state: if busy {
                JobState::Waiting
            } else {
                JobState::Running
            },
            progress: Arc::new(Progress::default()),
            cancel: CancellationToken::new(),
            started: Arc::new(AtomicBool::new(false)),
            speed: SpeedMeter::new(),
            ended_at: None,
        };
        let r = (job.id, job.progress.clone(), job.cancel.clone());
        self.jobs.push(job);
        r
    }

    /// With nothing running, the oldest waiting send becomes `Running`; its id.
    pub fn next_waiting(&mut self) -> Option<u64> {
        if self.jobs.iter().any(|j| j.state == JobState::Running) {
            return None;
        }
        let job = self
            .jobs
            .iter_mut()
            .find(|j| j.state == JobState::Waiting)?;
        job.state = JobState::Running;
        Some(job.id)
    }

    /// The send in the `Running` state, if any.
    pub fn running_id(&self) -> Option<u64> {
        self.jobs
            .iter()
            .find(|j| j.state == JobState::Running)
            .map(|j| j.id)
    }

    /// The flag a send's task sets when it begins sending (until then its
    /// row reads [`PREPARING`]).
    pub fn started_flag(&self, id: u64) -> Option<Arc<AtomicBool>> {
        self.jobs
            .iter()
            .find(|j| j.id == id)
            .map(|j| j.started.clone())
    }

    /// A send failed for a reason that is not a [`PushError`] (`text` is shown);
    /// after a cancel was asked for it counts as cancelled.
    pub fn fail(&mut self, id: u64, text: &str) {
        let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) else {
            return;
        };
        job.state = match job.cancel.is_cancelled() {
            true => JobState::Cancelled,
            false => JobState::Failed(text.to_string()),
        };
        job.ended_at = Some(Instant::now());
    }

    /// A send ended. An error after its cancel was asked for counts as cancelled.
    pub fn finish(&mut self, id: u64, r: Result<Vec<String>, PushError>) {
        let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) else {
            return;
        };
        job.state = match r {
            Ok(saved) => JobState::Done { saved },
            Err(PushError::Cancelled) => JobState::Cancelled,
            Err(_) if job.cancel.is_cancelled() => JobState::Cancelled,
            Err(e) => JobState::Failed(e.to_string()),
        };
        job.ended_at = Some(Instant::now());
    }

    /// [취소]: a waiting send is cancelled at once; a running one is told to
    /// stop (it becomes `Cancelled` when its task reports back).
    pub fn cancel(&mut self, id: u64) {
        let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) else {
            return;
        };
        job.cancel.cancel();
        if job.state == JobState::Waiting {
            job.state = JobState::Cancelled;
            job.ended_at = Some(Instant::now());
        }
    }

    /// Cancels everything still waiting or running (the window is closing).
    pub fn cancel_all(&mut self) {
        let ids: Vec<u64> = self.jobs.iter().map(|j| j.id).collect();
        for id in ids {
            self.cancel(id);
        }
    }

    /// [닫기] on a failed row.
    pub fn dismiss(&mut self, id: u64) {
        self.jobs.retain(|j| j.id != id);
    }

    /// Something is waiting or running.
    pub fn busy(&self) -> bool {
        self.jobs
            .iter()
            .any(|j| matches!(j.state, JobState::Running | JobState::Waiting))
    }

    /// The panel's rows at `now`. Drops finished and cancelled rows older than
    /// [`FADE`]; samples the speed of the running send (call it at least once a
    /// second while one runs).
    pub fn rows(&mut self, now: Instant) -> Vec<Row> {
        self.jobs.retain(|j| match (&j.state, j.ended_at) {
            (JobState::Done { .. } | JobState::Cancelled, Some(t)) => {
                now.saturating_duration_since(t) < FADE
            }
            _ => true,
        });
        self.jobs
            .iter_mut()
            .map(|j| {
                let (text, fraction) = match &j.state {
                    JobState::Waiting => (format!("대기 중: {}", j.label), None),
                    JobState::Running if !j.started.load(Ordering::Relaxed) => {
                        (format!("보내는 중: {} — {PREPARING}", j.label), Some(0.0))
                    }
                    JobState::Running => {
                        let done = j.progress.done.load(Ordering::Relaxed);
                        let total = j.progress.total.load(Ordering::Relaxed);
                        let speed = j.speed.sample(now, done);
                        let fraction = match total {
                            0 => 1.0,
                            t => (done.min(t) as f64 / t as f64) as f32,
                        };
                        let pct = match total {
                            0 => 100,
                            t => (u128::from(done.min(t)) * 100 / u128::from(t)) as u32,
                        };
                        (
                            format!(
                                "보내는 중: {} — {pct}% · {}/s",
                                j.label,
                                fmt_bytes(speed as u64)
                            ),
                            Some(fraction),
                        )
                    }
                    JobState::Done { .. } => {
                        (format!("보냄: {} (상대 PC 바탕화면)", j.label), None)
                    }
                    JobState::Cancelled => (format!("취소했습니다: {}", j.label), None),
                    JobState::Failed(why) => (format!("보내지 못함: {} — {why}", j.label), None),
                };
                let open = matches!(j.state, JobState::Waiting | JobState::Running);
                Row {
                    id: j.id,
                    text,
                    fraction,
                    can_cancel: open && !j.cancel.is_cancelled(),
                    can_dismiss: matches!(j.state, JobState::Failed(_)),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::Refusal;

    #[test]
    fn second_job_waits_then_runs() {
        let mut t = Transfers::default();
        let (a, ..) = t.add("a.txt".into());
        let (b, ..) = t.add("사진".into());
        let rows = t.rows(Instant::now());
        assert!(
            rows[0].text.starts_with("보내는 중: a.txt"),
            "{}",
            rows[0].text
        );
        assert!(
            rows[1].text.starts_with("대기 중: 사진"),
            "{}",
            rows[1].text
        );
        assert_eq!(rows[1].fraction, None);
        assert!(rows[1].can_cancel);
        assert_eq!(t.next_waiting(), None, "a still runs");
        t.finish(a, Ok(vec!["a.txt".into()]));
        assert_eq!(t.next_waiting(), Some(b));
        assert_eq!(t.next_waiting(), None);
    }

    #[test]
    fn running_row_text() {
        let mut t = Transfers::default();
        let (a, progress, _) = t.add("a.txt".into());
        t.started_flag(a).unwrap().store(true, Ordering::Relaxed);
        const MIB: u64 = 1 << 20;
        progress.total.store(200 * MIB, Ordering::Relaxed);
        // 12.3 MB (12_897_485 B) in the last second.
        progress
            .done
            .store(100 * MIB - 12_897_485, Ordering::Relaxed);
        let t0 = Instant::now();
        t.rows(t0);
        progress.done.store(100 * MIB, Ordering::Relaxed);
        let rows = t.rows(t0 + Duration::from_secs(1));
        assert_eq!(
            rows[0],
            Row {
                id: a,
                text: "보내는 중: a.txt — 50% · 12.3 MB/s".into(),
                fraction: Some(0.5),
                can_cancel: true,
                can_dismiss: false,
            }
        );
    }

    #[test]
    fn running_row_with_nothing_to_count_is_full() {
        let mut t = Transfers::default();
        let (a, ..) = t.add("빈 폴더".into());
        t.started_flag(a).unwrap().store(true, Ordering::Relaxed);
        let rows = t.rows(Instant::now());
        assert_eq!(rows[0].fraction, Some(1.0));
        assert_eq!(rows[0].text, "보내는 중: 빈 폴더 — 100% · 0 B/s");
    }

    #[test]
    fn running_row_before_it_begins_is_preparing() {
        let mut t = Transfers::default();
        let (a, ..) = t.add("사진".into());
        let rows = t.rows(Instant::now());
        assert_eq!(rows[0].text, "보내는 중: 사진 — 준비 중…");
        assert_eq!(rows[0].fraction, Some(0.0));
        assert!(rows[0].can_cancel);
        t.started_flag(a).unwrap().store(true, Ordering::Relaxed);
        assert!(t.rows(Instant::now())[0].text.contains("100%"));
    }

    #[test]
    fn failed_with_text() {
        let mut t = Transfers::default();
        let (a, ..) = t.add("a.txt".into());
        t.fail(a, "안 됨");
        assert_eq!(t.rows(Instant::now())[0].text, "보내지 못함: a.txt — 안 됨");
        let (b, ..) = t.add("b.txt".into());
        t.cancel(b);
        t.fail(b, "안 됨");
        assert_eq!(t.rows(Instant::now())[1].text, "취소했습니다: b.txt");
    }

    #[test]
    fn done_rows_fade_failed_rows_stay() {
        let mut t = Transfers::default();
        let (a, ..) = t.add("a.txt".into());
        let (b, ..) = t.add("b".into());
        t.finish(a, Ok(vec!["a.txt".into()]));
        assert_eq!(t.next_waiting(), Some(b));
        t.finish(b, Err(PushError::Refused(Refusal::NoUser)));
        let now = Instant::now();
        let rows = t.rows(now + Duration::from_secs(4));
        assert_eq!(rows[0].text, "보냄: a.txt (상대 PC 바탕화면)");
        assert!(!rows[0].can_cancel && !rows[0].can_dismiss);
        let rows = t.rows(now + Duration::from_secs(6));
        assert_eq!(rows.len(), 1);
        let rows = t.rows(now + Duration::from_secs(60));
        assert_eq!(
            rows[0].text,
            "보내지 못함: b — 상대 컴퓨터에 로그인한 사용자가 없어 파일을 받을 수 없습니다"
        );
        assert!(rows[0].can_dismiss && !rows[0].can_cancel);
        t.dismiss(b);
        assert!(t.rows(now + Duration::from_secs(61)).is_empty());
    }

    #[test]
    fn cancelled_row() {
        let mut t = Transfers::default();
        let (a, _, cancel) = t.add("a.txt".into());
        t.cancel(a);
        assert!(cancel.is_cancelled());
        let rows = t.rows(Instant::now());
        assert!(!rows[0].can_cancel, "cancel already asked for");
        t.finish(a, Err(PushError::Cancelled));
        assert_eq!(t.rows(Instant::now())[0].text, "취소했습니다: a.txt");
        assert!(!t.busy());
    }

    #[test]
    fn error_after_cancel_counts_as_cancelled() {
        let mut t = Transfers::default();
        let (a, ..) = t.add("a.txt".into());
        t.cancel(a);
        t.finish(a, Err(PushError::Connection));
        assert_eq!(t.rows(Instant::now())[0].text, "취소했습니다: a.txt");
    }

    #[test]
    fn cancelling_a_waiting_job_ends_it_at_once() {
        let mut t = Transfers::default();
        let (a, ..) = t.add("a.txt".into());
        let (b, ..) = t.add("b.txt".into());
        t.cancel(b);
        assert_eq!(t.rows(Instant::now())[1].text, "취소했습니다: b.txt");
        t.finish(a, Ok(vec![]));
        assert_eq!(t.next_waiting(), None);
        assert!(!t.busy());
    }

    #[test]
    fn labels() {
        assert_eq!(label_of(&[PathBuf::from(r"C:\a\사진")]), "사진");
        assert_eq!(label_of(&[PathBuf::from(r"C:\a\사진\")]), "사진");
        assert_eq!(
            label_of(&[
                PathBuf::from(r"C:\a.txt"),
                PathBuf::from(r"C:\b"),
                PathBuf::from(r"C:\c")
            ]),
            "a.txt 외 2개"
        );
        assert_eq!(label_of(&[PathBuf::from(r"D:\")]), r"D:\");
    }
}
