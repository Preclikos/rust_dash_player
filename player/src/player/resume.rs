//! Rebuilding a pipeline that failed under a running title: the picture ran
//! out, the audio pipeline broke or the audio output died. All three carry on
//! from the current position the way a seek does.

use super::*;

/// How often playback may resume by itself after a failure around the same
/// place before it is reported as an error.
pub(super) struct ResumeBudget {
    spent: u32,
    last_position_ms: u64,
}

impl ResumeBudget {
    pub(super) const MAX: u32 = 3;
    /// Playback that got this far from the last premature end has recovered.
    const RESET_MS: u64 = 30_000;

    pub(super) fn new() -> Self {
        Self { spent: 0, last_position_ms: 0 }
    }

    /// The number of this attempt, or `None` when they are used up.
    pub(super) fn take(&mut self, position_ms: u64) -> Option<u32> {
        if position_ms.abs_diff(self.last_position_ms) > Self::RESET_MS {
            self.spent = 0;
        }
        self.last_position_ms = position_ms;
        if self.spent >= Self::MAX {
            return None;
        }
        self.spent += 1;
        Some(self.spent)
    }
}

/// One generation's handle on the play loop: asks it to rebuild the pipeline.
pub(super) struct Resume<A> {
    /// The stop epoch this generation started with.
    pub(super) epoch: u64,
    pub(super) stop_epoch: Arc<AtomicU64>,
    pub(super) seek_target: Arc<RwLock<Option<Duration>>>,
    pub(super) stop: Arc<Notify>,
    pub(super) stop_flag: Arc<AtomicBool>,
    pub(super) sink: Arc<A>,
    pub(super) stats: Arc<StatsState>,
    pub(super) rebuild_reason: Arc<StdMutex<BufferingReason>>,
}

impl<A> Clone for Resume<A> {
    fn clone(&self) -> Self {
        Self {
            epoch: self.epoch,
            stop_epoch: Arc::clone(&self.stop_epoch),
            seek_target: Arc::clone(&self.seek_target),
            stop: Arc::clone(&self.stop),
            stop_flag: Arc::clone(&self.stop_flag),
            sink: Arc::clone(&self.sink),
            stats: Arc::clone(&self.stats),
            rebuild_reason: Arc::clone(&self.rebuild_reason),
        }
    }
}

impl<A: AudioSink> Resume<A> {
    /// End this generation and have the next one start at `target`. Not after
    /// a `stop()`: a stopped player stays stopped. A seek that is already
    /// pending wins. Returns whether a rebuild follows.
    pub(super) async fn at(&self, target: Duration) -> bool {
        let mut slot = self.seek_target.write().await;
        if self.stop_epoch.load(Ordering::SeqCst) != self.epoch {
            return false;
        }
        if slot.is_none() {
            *slot = Some(target);
            *self.stats.clock_sample.lock().unwrap() = None;
            *self.rebuild_reason.lock().unwrap() = BufferingReason::Stall;
        }
        interrupt_generation(&self.stop_flag, &self.stop, &*self.sink);
        true
    }
}

/// Playback has to get this far before an audio failure counts as a break
/// rather than as audio that never worked (a codec this device cannot play).
const AUDIO_WORKED_MS: u64 = 5_000;

/// Waits for a generation's audio pipeline and deals with its failure, which
/// used to be only logged: the title went on without sound and nobody knew.
///
/// A failed download, or a failure after audio had been playing, rebuilds the
/// pipeline (within `budget`). Audio that never worked is left as it is, the
/// picture plays on. The host hears about it either way.
pub(super) async fn watch_audio_pipeline<A: AudioSink>(
    audio: crate::rt::JoinHandle<Result<(), Box<dyn Error + Send + Sync>>>,
    resume: Resume<A>,
    budget: Arc<StdMutex<ResumeBudget>>,
    start_ms: u64,
    position_ms: Arc<AtomicU64>,
    events: Arc<crate::debug::EventBus>,
) {
    let Some(error) = flatten_task_result("audio_play", audio.await) else { return };
    if resume.stop_flag.load(Ordering::Relaxed) {
        // Torn down, not broken.
        return;
    }
    resume.stats.debug.log("audio", format!("audio pipeline failed: {error}"));
    let position = position_ms.load(Ordering::Relaxed);
    let recoverable = crate::net::request_error_kind(error.as_ref()).is_some()
        || position.saturating_sub(start_ms) > AUDIO_WORKED_MS;
    let attempt = if recoverable { budget.lock().unwrap().take(position) } else { None };
    let outcome = match attempt {
        Some(n) => {
            if !resume.at(Duration::from_millis(position)).await {
                return;
            }
            resume.stats.pipeline_retries.fetch_add(1, Ordering::Relaxed);
            format!("resuming, {n}/{}", ResumeBudget::MAX)
        }
        None => "playing on without sound".to_string(),
    };
    let _ = events.send(PlayerEvent::GlitchRecovered {
        detail: format!("audio pipeline failed at {position} ms ({outcome}): {error}"),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestSink;

    #[test]
    fn a_stream_that_keeps_ending_at_one_place_is_given_up() {
        let mut b = ResumeBudget::new();
        assert_eq!(b.take(6_000), Some(1));
        assert_eq!(b.take(6_500), Some(2));
        assert_eq!(b.take(7_000), Some(3));
        assert_eq!(b.take(7_000), None);
    }

    #[test]
    fn playing_on_restores_the_budget() {
        let mut b = ResumeBudget::new();
        for _ in 0..ResumeBudget::MAX {
            b.take(6_000);
        }
        assert_eq!(b.take(40_000), Some(1));
    }

    fn resume(pending: Option<Duration>) -> Resume<TestSink> {
        Resume {
            epoch: 4,
            stop_epoch: Arc::new(AtomicU64::new(4)),
            seek_target: Arc::new(RwLock::new(pending)),
            stop: Arc::new(Notify::new()),
            stop_flag: Arc::new(AtomicBool::new(false)),
            sink: Arc::new(TestSink::new(1_000)),
            stats: Arc::new(StatsState::default()),
            rebuild_reason: Arc::new(StdMutex::new(BufferingReason::Seek)),
        }
    }

    #[tokio::test]
    async fn resumes_where_it_ended() {
        let r = resume(None);
        assert!(r.at(Duration::from_secs(6)).await);
        assert_eq!(*r.seek_target.read().await, Some(Duration::from_secs(6)));
        assert!(r.stop_flag.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_stopped_player_stays_stopped() {
        let r = resume(None);
        r.stop_epoch.store(5, Ordering::SeqCst);
        assert!(!r.at(Duration::from_secs(6)).await);
        assert_eq!(*r.seek_target.read().await, None);
    }

    #[tokio::test]
    async fn a_pending_seek_wins() {
        let seek = Some(Duration::from_secs(90));
        let r = resume(seek);
        assert!(r.at(Duration::from_secs(6)).await);
        assert_eq!(*r.seek_target.read().await, seek);
    }

    /// Runs the audio watch on a pipeline that failed at `position_ms`;
    /// returns where playback resumes and what the host was told.
    async fn audio_fails(
        error: Box<dyn Error + Send + Sync>,
        position_ms: u64,
        stopped: bool,
    ) -> (Option<Duration>, Option<String>) {
        let r = resume(None);
        r.stop_flag.store(stopped, Ordering::Relaxed);
        let events = Arc::new(crate::debug::EventBus::new(8, Arc::clone(&r.stats)));
        let mut rx = events.subscribe();
        watch_audio_pipeline(
            crate::rt::spawn(async move { Err(error) }),
            r.clone(),
            Arc::new(StdMutex::new(ResumeBudget::new())),
            0,
            Arc::new(AtomicU64::new(position_ms)),
            events,
        )
        .await;
        let told = match rx.try_recv() {
            Ok(PlayerEvent::GlitchRecovered { detail }) => Some(detail),
            _ => None,
        };
        let target = *r.seek_target.read().await;
        (target, told)
    }

    #[tokio::test]
    async fn audio_that_breaks_is_restarted_in_place() {
        let (target, told) = audio_fails("decoder died".into(), 60_000, false).await;
        assert_eq!(target, Some(Duration::from_secs(60)));
        assert!(told.unwrap().contains("resuming, 1/3"));

        // A download that failed right at the start is worth another try too.
        let network = crate::net::RequestError::new(PlayerErrorKind::Network, "no route");
        assert!(audio_fails(Box::new(network), 0, false).await.0.is_some());
    }

    #[tokio::test]
    async fn audio_that_never_worked_leaves_the_picture_playing() {
        let (target, told) = audio_fails("Unsupported audio codec: dtsc".into(), 0, false).await;
        assert_eq!(target, None);
        assert!(told.unwrap().contains("without sound"));
    }

    #[tokio::test]
    async fn a_teardown_is_not_an_audio_failure() {
        assert_eq!(audio_fails("receiver gone".into(), 60_000, true).await, (None, None));
    }
}
