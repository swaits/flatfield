//! A single background result. An empty mailbox means "still running"
//! only as long as the worker can still send.
use flatfield_audio::AudioError;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};
use std::time::Instant;

pub(crate) struct Worker<T>(Receiver<T>);

impl<T: Send + 'static> Worker<T> {
    pub(crate) fn start(ctx: &egui::Context, run: impl FnOnce() -> T + Send + 'static) -> Self {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            if let Ok(value) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
                let _ = tx.send(value);
            }
            drop(tx);
            ctx.request_repaint();
        });
        Self(rx)
    }

    pub(crate) fn poll(&self) -> Option<Result<T, ()>> {
        match self.0.try_recv() {
            Ok(value) => Some(Ok(value)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(())),
        }
    }

    /// As [`Self::poll`], waiting until `deadline` (with none, until it ends).
    pub(crate) fn wait(&self, deadline: Option<Instant>) -> Option<Result<T, ()>> {
        let got = match deadline {
            Some(d) => self
                .0
                .recv_timeout(d.saturating_duration_since(Instant::now())),
            None => self.0.recv().map_err(RecvTimeoutError::from),
        };
        match got {
            Ok(value) => Some(Ok(value)),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Err(())),
        }
    }
}

impl<T: Send + 'static, E: From<AudioError> + Send + 'static> Worker<Result<T, E>> {
    pub(crate) fn audio_result(&self) -> Option<Result<T, E>> {
        self.poll().map(|result| {
            result.unwrap_or_else(|()| {
                Err(AudioError::Backend("audio stopped unexpectedly".into()).into())
            })
        })
    }
}

/// Keep the existing status row available for retry after a failed job.
pub(crate) fn retry(ui: &mut egui::Ui, message: &str) -> bool {
    ui.set_min_height(crate::review::WORK_ROW_H);
    let retry = ui.button("Try again").clicked();
    ui.add(egui::Label::new(message).truncate());
    if retry {
        ui.ctx().request_repaint();
    }
    retry
}

#[cfg(test)]
mod tests {
    use crate::FlatfieldApp;
    use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
    use flatfield_audio::FakeBackend;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
        h.get_all_by_label(label)
            .find(|n| n.accesskit_node().role() == egui::Role::Button)
            .unwrap_or_else(|| panic!("missing {label}"))
            .click();
        h.step();
        h.step();
    }

    fn wait(h: &mut Harness<'_, FlatfieldApp>, ready: impl Fn(&FlatfieldApp) -> bool) {
        let start = Instant::now();
        while !ready(h.state()) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "worker stuck, error {:?}",
                h.state().error_message()
            );
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
    }

    #[test]
    fn audio_panic_can_retry() {
        level_and_exit(true);
    }

    #[test]
    fn window_close_stops_sound() {
        level_and_exit(false);
    }

    fn level_and_exit(panic_once: bool) {
        let first = AtomicBool::new(panic_once);
        let silent = Arc::new(AtomicBool::new(false));
        let heard = Arc::clone(&silent);
        let mut backend = FakeBackend::with_closure(move |block| {
            assert!(
                !first.swap(false, Ordering::Relaxed),
                "forced worker failure"
            );
            heard.store(block.iter().all(|&v| v == 0.0), Ordering::Relaxed);
            block.iter().map(|v| v * 0.04).collect()
        });
        backend.ambient = vec![1e-5, -1e-5];
        let mut h = Harness::builder()
            .with_size(egui::vec2(1280.0, 800.0))
            .build_eframe(move |cc| FlatfieldApp::new(cc, Arc::new(backend), true));
        wait(&mut h, |s| !s.devices_loading());
        for label in [
            "New measurement",
            "Next: Connect",
            "Next: Level",
            "Start test sound",
        ] {
            click(&mut h, label);
        }
        if panic_once {
            wait(&mut h, |s| {
                !s.is_level_running() && s.error_message().is_some()
            });
            click(&mut h, "Try again");
        }
        wait(&mut h, |s| {
            s.level_view().is_some_and(|v| v.assessment.is_some())
        });
        assert!(h.state().is_level_running() && h.state().error_message().is_none());
        assert!(!silent.load(Ordering::Relaxed));
        eframe::App::on_exit(h.state_mut());
        wait(&mut h, |s| !s.is_level_running());
    }
}
