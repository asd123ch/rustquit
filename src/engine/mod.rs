//! Engine: manages one watcher per running app and reacts to AX events.
//! Central rule: notifications are only triggers — for every decision the
//! window count is queried fresh, so cached counts cannot go stale.

pub mod ax;
mod counter;
mod quitter;
pub mod recent;
mod spaces;
mod watcher;
pub(crate) mod workspace;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use objc2_application_services::AXUIElement;
use objc2_core_foundation::CFRetained;
use objc2_foundation::NSTimer;

use watcher::Watcher;

use crate::config::{Config, ConfigHandle, FilterMode, is_app_listed};
use recent::RecentQuitsHandle;

/// AX and CG may both briefly lose windows during a Space switch. Do not
/// use signals from this interval to start or resume an auto-quit.
const SPACE_CHANGE_GRACE: Duration = Duration::from_secs(3);
const PENDING_TERMINATION_TIMEOUT_SECS: f64 = 30.0;
const RECOUNT_QUEUE_CAPACITY: usize = 256;
const WINDOW_SYNC_RETRY_SECS: f64 = 0.5;
const WINDOW_SYNC_RETRY_LIMIT: u8 = 6;

/// Apps that hide themselves when their last window is closed
/// (close-to-background behaviour). From the outside, that state is
/// indistinguishable from the user pressing Cmd+H — the "restore windows on
/// unhide" memory lives inside the app process only. For the apps listed
/// here, hidden + an ordered-out standard window is treated as "the user
/// closed the last window" instead of "the user hid the app".
const CLOSE_TO_BACKGROUND_BUNDLE_IDS: &[&str] = &["com.hnc.discord"];

fn is_close_to_background(bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| {
        CLOSE_TO_BACKGROUND_BUNDLE_IDS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(id))
    })
}

#[derive(Clone, Copy, Debug)]
enum RecountPhase {
    WindowDestroyed,
    WindowStateChanged,
    FinalCheck(QuitEvidence),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum QuitEvidence {
    WindowDestroyed,
    WindowStateChanged,
    /// The app hid after deactivation and two AX recounts found no standard
    /// windows. This is stronger than deactivation alone: stale CG surfaces
    /// without an onscreen flag may be ignored, while visible and confirmed
    /// inactive-Space windows still veto the quit.
    HiddenWindowless,
}

impl QuitEvidence {
    fn cg_policy(self) -> counter::CgWindowPolicy {
        match self {
            Self::WindowDestroyed | Self::HiddenWindowless => counter::CgWindowPolicy::Confirmed,
            Self::WindowStateChanged => counter::CgWindowPolicy::Conservative,
        }
    }
}

struct RecountRequest {
    pid: libc::pid_t,
    generation: u64,
    phase: RecountPhase,
}

impl RecountRequest {
    fn for_stable_space(
        pid: libc::pid_t,
        generation: u64,
        phase: RecountPhase,
        space_change_recent: bool,
    ) -> Option<Self> {
        (!space_change_recent).then_some(Self {
            pid,
            generation,
            phase,
        })
    }
}

struct RecountResult {
    request: RecountRequest,
    count: ax::AxResult<counter::WindowCount>,
    /// Normal windows that may contradict the triggering AX signal, computed
    /// on the worker because CGWindowList enumeration must not run on the main
    /// thread. `None` before the final check or if the list was unavailable.
    cg_count: Option<usize>,
}

struct PendingTermination {
    bundle_id: String,
    name: String,
    generation: u64,
    requested_at: Instant,
}

struct QuitSnapshot {
    generation: u64,
    allowed: bool,
    terminated: bool,
    finished_launching: bool,
    pending: bool,
    space_change_recent: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum QuitStep {
    Cancel,
    Recount,
    Terminate,
}

// None means the independent final CG check has not run yet. Some(None)
// means it ran but failed, which must never authorize termination.
fn next_quit_step(
    snapshot: &QuitSnapshot,
    generation: u64,
    cg_count: Option<Option<usize>>,
) -> QuitStep {
    if snapshot.generation != generation
        || !snapshot.allowed
        || snapshot.terminated
        || !snapshot.finished_launching
        || snapshot.pending
        || snapshot.space_change_recent
    {
        return QuitStep::Cancel;
    }
    match cg_count {
        None => QuitStep::Recount,
        Some(Some(0)) => QuitStep::Terminate,
        Some(_) => QuitStep::Cancel,
    }
}

fn next_generation(nonce: &Cell<u64>) -> u64 {
    let next = nonce.get().wrapping_add(1).max(1);
    nonce.set(next);
    next
}

fn invalidate_generations<'a>(nonce: &Cell<u64>, generations: impl Iterator<Item = &'a Cell<u64>>) {
    for generation in generations {
        generation.set(next_generation(nonce));
    }
}

fn space_change_recent_at(last: Option<Instant>, now: Instant) -> bool {
    last.is_some_and(|last| now.saturating_duration_since(last) < SPACE_CHANGE_GRACE)
}

/// Ordered-out standard windows are ambiguous: they may be app-internal
/// close-to-background state, but during a Space transition a real window
/// can briefly look exactly the same. Ignore them only for a known app that
/// is also reported hidden; every other case stays alive.
fn ordered_out_blocks_quit(watcher: &Watcher, ordered_out: usize) -> bool {
    let bundle_id = watcher.app.bundleIdentifier().map(|b| b.to_string());
    ordered_out_blocks_quit_for(bundle_id.as_deref(), watcher.app.isHidden(), ordered_out)
}

fn ordered_out_blocks_quit_for(bundle_id: Option<&str>, hidden: bool, ordered_out: usize) -> bool {
    ordered_out != 0 && !(hidden && is_close_to_background(bundle_id))
}

fn decide_quit(config: &Config, bundle_id: Option<&str>) -> bool {
    if !config.enabled {
        return false;
    }
    let Some(bundle_id) = bundle_id else {
        // Never touch apps without a bundle ID (bare binaries).
        return false;
    };
    if crate::protected::is_protected_bundle_id(bundle_id) {
        return false;
    }
    // Apps marked "keep running" are never auto-quit — even while the
    // keep-alive master toggle is off, quitting them is clearly against
    // the user's intent (and would make RustQuit fight itself).
    if is_app_listed(&config.keep_alive_apps, bundle_id) {
        return false;
    }
    let listed = is_app_listed(&config.apps, bundle_id);
    match config.mode {
        FilterMode::Whitelist => listed,
        FilterMode::Blacklist => !listed,
    }
}

pub struct Engine {
    watchers: RefCell<HashMap<libc::pid_t, Watcher>>,
    workspace_tokens: RefCell<Vec<workspace::ObserverToken>>,
    pending_terminations: RefCell<HashMap<libc::pid_t, PendingTermination>>,
    recount_tx: SyncSender<RecountRequest>,
    recount_rx: RefCell<Receiver<RecountResult>>,
    recount_timer: RefCell<Option<Retained<NSTimer>>>,
    /// Requests sent to the worker whose results have not been drained yet.
    /// The drain timer only runs while this is non-zero, so an idle RustQuit
    /// causes no periodic wake-ups at all.
    outstanding_recounts: Cell<usize>,
    generation_nonce: Cell<u64>,
    own_pid: libc::pid_t,
    config: ConfigHandle,
    recent_quits: RecentQuitsHandle,
    last_space_change: Cell<Option<Instant>>,
}

impl Engine {
    /// Starts the engine: registers running apps and subscribes to
    /// launch/terminate/deactivate. Must only be called once the
    /// Accessibility permission has been granted.
    pub fn start(config: ConfigHandle, recent_quits: RecentQuitsHandle) -> io::Result<Rc<Engine>> {
        ax::configure_messaging_timeout().map_err(|error| {
            io::Error::other(format!("cannot set Accessibility timeout: {error:?}"))
        })?;
        let (recount_tx, worker_rx) = mpsc::sync_channel::<RecountRequest>(RECOUNT_QUEUE_CAPACITY);
        let (worker_tx, recount_rx) = mpsc::sync_channel::<RecountResult>(RECOUNT_QUEUE_CAPACITY);
        thread::Builder::new()
            .name("rustquit-ax-recount".to_string())
            .spawn(move || {
                while let Ok(request) = worker_rx.recv() {
                    let count = counter::effective_window_count(request.pid);
                    let cg_count = match request.phase {
                        RecountPhase::FinalCheck(evidence) => {
                            counter::cg_window_count(request.pid, evidence.cg_policy())
                        }
                        RecountPhase::WindowDestroyed | RecountPhase::WindowStateChanged => None,
                    };
                    if worker_tx
                        .send(RecountResult {
                            request,
                            count,
                            cg_count,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })?;

        let engine = Rc::new(Engine {
            watchers: RefCell::new(HashMap::new()),
            workspace_tokens: RefCell::new(Vec::new()),
            pending_terminations: RefCell::new(HashMap::new()),
            recount_tx,
            recount_rx: RefCell::new(recount_rx),
            recount_timer: RefCell::new(None),
            outstanding_recounts: Cell::new(0),
            generation_nonce: Cell::new(0),
            own_pid: std::process::id() as libc::pid_t,
            config,
            recent_quits,
            last_space_change: Cell::new(None),
        });
        for app in workspace::regular_running_apps() {
            engine.add_watcher(app);
        }
        let tokens = workspace::subscribe(&engine);
        engine.workspace_tokens.replace(tokens);
        tracing::info!(
            apps = engine.watchers.borrow().len(),
            "engine started, watching running apps"
        );
        Ok(engine)
    }

    /// Starts the drain timer if it is not already running. It stops itself
    /// once every outstanding result has been drained.
    fn ensure_recount_timer(self: &Rc<Self>) {
        if self.recount_timer.borrow().is_some() {
            return;
        }
        let engine = Rc::downgrade(self);
        let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
            catch_callback_panic("recount timer", || {
                if let Some(engine) = engine.upgrade() {
                    engine.drain_recount_results();
                }
            });
        });
        let timer =
            unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.05, true, &block) };
        self.recount_timer.replace(Some(timer));
    }

    fn stop_recount_timer(&self) {
        if let Some(timer) = self.recount_timer.borrow_mut().take() {
            timer.invalidate();
        }
    }

    fn add_watcher(self: &Rc<Self>, app: Retained<NSRunningApplication>) {
        self.add_watcher_inner(app, true);
    }

    fn add_watcher_inner(self: &Rc<Self>, app: Retained<NSRunningApplication>, may_retry: bool) {
        let pid = app.processIdentifier();
        if pid == self.own_pid || self.watchers.borrow().contains_key(&pid) {
            return;
        }
        let generation = next_generation(&self.generation_nonce);
        match Watcher::new(app.clone(), Rc::downgrade(self), generation) {
            Ok((watcher, windows_ready)) => {
                tracing::debug!(pid, "watcher created");
                self.watchers.borrow_mut().insert(pid, watcher);
                if !windows_ready {
                    self.schedule_window_sync(pid, 1);
                }
            }
            Err(err) => {
                // Affects only this one app; e.g. its AX tree is not ready
                // right after launch → retry exactly once after 2 s.
                tracing::debug!(pid, ?err, may_retry, "cannot create watcher");
                if may_retry {
                    let engine = Rc::downgrade(self);
                    let block = block2::RcBlock::new(
                        move |_timer: std::ptr::NonNull<objc2_foundation::NSTimer>| {
                            catch_callback_panic("watcher retry timer", || {
                                if let Some(engine) = engine.upgrade()
                                    && !app.isTerminated()
                                {
                                    engine.add_watcher_inner(app.clone(), false);
                                }
                            });
                        },
                    );
                    let _ = unsafe {
                        objc2_foundation::NSTimer::scheduledTimerWithTimeInterval_repeats_block(
                            2.0, false, &block,
                        )
                    };
                }
            }
        }
    }

    fn schedule_window_sync(self: &Rc<Self>, pid: libc::pid_t, attempt: u8) {
        let engine = Rc::downgrade(self);
        let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
            catch_callback_panic("window sync retry timer", || {
                if let Some(engine) = engine.upgrade() {
                    engine.retry_window_sync(pid, attempt);
                }
            });
        });
        let _ = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_repeats_block(
                WINDOW_SYNC_RETRY_SECS,
                false,
                &block,
            )
        };
    }

    fn retry_window_sync(self: &Rc<Self>, pid: libc::pid_t, attempt: u8) {
        let result = {
            let watchers = self.watchers.borrow();
            let Some(watcher) = watchers.get(&pid) else {
                return;
            };
            watcher.refresh_windows()
        };
        match result {
            Ok(()) => tracing::debug!(pid, attempt, "initial windows synchronized"),
            Err(err) if attempt < WINDOW_SYNC_RETRY_LIMIT => {
                tracing::debug!(pid, attempt, ?err, "initial window sync not ready");
                self.schedule_window_sync(pid, attempt + 1);
            }
            Err(err) => {
                tracing::debug!(pid, attempt, ?err, "initial window sync abandoned");
            }
        }
    }

    pub(crate) fn on_app_launched(self: &Rc<Self>, app: Retained<NSRunningApplication>) {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            return;
        }
        self.add_watcher(app);
    }

    pub(crate) fn on_app_terminated(&self, pid: libc::pid_t) {
        if self.watchers.borrow_mut().remove(&pid).is_some() {
            tracing::debug!(pid, "app terminated, watcher removed");
        }
        if let Some(pending) = self.pending_terminations.borrow_mut().remove(&pid)
            && pending.requested_at.elapsed().as_secs_f64() <= PENDING_TERMINATION_TIMEOUT_SECS
        {
            self.recent_quits
                .push_auto_quit(pending.bundle_id, pending.name);
        }
    }

    /// Weak fallback trigger for apps without reliable AX destroy events.
    /// Focus changes and deactivation still require two fresh window counts.
    pub(crate) fn on_window_state_changed(self: &Rc<Self>, pid: libc::pid_t) {
        let watchers = self.watchers.borrow();
        let Some(watcher) = watchers.get(&pid) else {
            return;
        };
        if !watcher.had_window.get() || !self.should_quit(watcher) {
            return;
        }
        self.request_recount(
            pid,
            watcher.generation.get(),
            RecountPhase::WindowStateChanged,
        );
    }

    pub(crate) fn on_space_changed(&self) {
        self.last_space_change.set(Some(Instant::now()));
        // AX and CG can briefly disagree while Mission Control moves windows
        // between visible and inactive Spaces. Invalidate every queued recount
        // and delayed quit immediately; only fresh post-transition evidence may
        // start another decision.
        let watchers = self.watchers.borrow();
        invalidate_generations(
            &self.generation_nonce,
            watchers.values().map(|watcher| &watcher.generation),
        );
        tracing::debug!(
            apps = watchers.len(),
            "active Space changed; cancelled pending quit checks"
        );
    }

    fn space_change_recent(&self) -> bool {
        space_change_recent_at(self.last_space_change.get(), Instant::now())
    }

    /// Called by the C callback (via CallbackContext) on the main thread.
    pub(crate) fn on_ax_event(
        self: &Rc<Self>,
        pid: libc::pid_t,
        notification: &str,
        element: &AXUIElement,
    ) {
        let watchers = self.watchers.borrow();
        let Some(watcher) = watchers.get(&pid) else {
            return;
        };
        match notification {
            ax::NOTIF_WINDOW_CREATED => {
                self.bump_generation(watcher);
                self.pending_terminations.borrow_mut().remove(&pid);
                let retained = unsafe { CFRetained::retain(NonNull::from(element)) };
                if let Err(error) = watcher.watch_window(retained) {
                    tracing::debug!(pid, ?error, "window type unavailable; scheduling retry");
                    self.schedule_window_sync(pid, 1);
                }
                tracing::debug!(pid, "window created");
            }
            ax::NOTIF_ELEMENT_DESTROYED => {
                watcher.forget_window(element);
                let generation = self.bump_generation(watcher);
                self.request_recount(pid, generation, RecountPhase::WindowDestroyed);
            }
            ax::NOTIF_MAIN_WINDOW_CHANGED | ax::NOTIF_FOCUSED_WINDOW_CHANGED => {
                drop(watchers);
                self.on_window_state_changed(pid);
            }
            _ => {}
        }
    }

    /// Decides from the config whether the app may be auto-quit.
    fn should_quit(&self, watcher: &Watcher) -> bool {
        // Re-check the activation policy at decision time, not just when the
        // watcher was created. Menu bar apps that flip to Regular only while
        // a window is open (many Tauri/Electron apps do this to get a proper
        // Dock presence and window focus) switch back to Accessory as the
        // window closes. Quitting them would kill an app the user expects to
        // keep living in the menu bar, so never quit an app that is not a
        // regular Dock app right now.
        if watcher.app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            return false;
        }
        // Defense in depth: never touch anything under /System/Library/.
        let path = watcher
            .app
            .bundleURL()
            .and_then(|url| url.path().map(|p| p.to_string()));
        if path
            .as_deref()
            .is_some_and(crate::protected::is_protected_path)
        {
            return false;
        }
        let bundle_id = watcher.app.bundleIdentifier().map(|b| b.to_string());
        decide_quit(&self.config.data.borrow(), bundle_id.as_deref())
    }

    /// Second half of the quit path, runs after the delay has elapsed.
    pub(crate) fn finish_quit(
        self: &Rc<Self>,
        pid: libc::pid_t,
        generation: u64,
        evidence: QuitEvidence,
    ) {
        let watchers = self.watchers.borrow();
        let Some(watcher) = watchers.get(&pid) else {
            return;
        };
        match next_quit_step(
            &self.quit_snapshot(watcher, pid, generation),
            generation,
            None,
        ) {
            QuitStep::Cancel => return,
            QuitStep::Recount => {}
            QuitStep::Terminate => unreachable!(),
        }
        drop(watchers);
        self.request_recount(pid, generation, RecountPhase::FinalCheck(evidence));
    }

    fn quit_snapshot(&self, watcher: &Watcher, pid: libc::pid_t, generation: u64) -> QuitSnapshot {
        QuitSnapshot {
            generation: watcher.generation.get(),
            allowed: watcher.generation.get() == generation && self.should_quit(watcher),
            terminated: watcher.app.isTerminated(),
            finished_launching: watcher.app.isFinishedLaunching(),
            pending: self.pending_terminations.borrow().contains_key(&pid),
            space_change_recent: self.space_change_recent(),
        }
    }

    fn request_recount(self: &Rc<Self>, pid: libc::pid_t, generation: u64, phase: RecountPhase) {
        let Some(request) =
            RecountRequest::for_stable_space(pid, generation, phase, self.space_change_recent())
        else {
            tracing::debug!(pid, ?phase, "recount ignored during Space transition");
            return;
        };
        match self.recount_tx.try_send(request) {
            Ok(()) => {
                self.outstanding_recounts
                    .set(self.outstanding_recounts.get() + 1);
                self.ensure_recount_timer();
            }
            Err(mpsc::TrySendError::Full(_)) => {
                tracing::debug!(pid, "AX recount queue full; dropping trigger");
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                tracing::error!("AX recount worker unavailable");
            }
        }
    }

    fn drain_recount_results(self: &Rc<Self>) {
        loop {
            let result = match self.recount_rx.borrow().try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    tracing::error!("AX recount worker disconnected");
                    self.outstanding_recounts.set(0);
                    break;
                }
            };
            self.outstanding_recounts
                .set(self.outstanding_recounts.get().saturating_sub(1));
            self.handle_recount_result(result);
        }
        if self.outstanding_recounts.get() == 0 {
            self.stop_recount_timer();
        }
    }

    fn handle_recount_result(self: &Rc<Self>, result: RecountResult) {
        let RecountResult {
            request,
            count,
            cg_count,
        } = result;
        let watchers = self.watchers.borrow();
        let Some(watcher) = watchers.get(&request.pid) else {
            return;
        };
        if watcher.generation.get() != request.generation {
            return;
        }
        let count = match count {
            Ok(count) => count,
            Err(err) => {
                tracing::debug!(pid = request.pid, ?err, "recount failed");
                return;
            }
        };
        tracing::debug!(
            pid = request.pid,
            phase = ?request.phase,
            effective = count.effective,
            ordered_out = count.ordered_out,
            ?cg_count,
            "recount result"
        );
        if count.effective != 0 || ordered_out_blocks_quit(watcher, count.ordered_out) {
            if count.ordered_out != 0 {
                tracing::debug!(
                    pid = request.pid,
                    "quit cancelled: ambiguous offscreen window"
                );
            }
            return;
        }

        match request.phase {
            RecountPhase::WindowDestroyed | RecountPhase::WindowStateChanged => {
                if !watcher.had_window.get() || !self.should_quit(watcher) {
                    return;
                }
                let delay = self.config.data.borrow().quit_delay_secs.max(0.05);
                let evidence = match request.phase {
                    RecountPhase::WindowDestroyed => QuitEvidence::WindowDestroyed,
                    RecountPhase::WindowStateChanged if watcher.app.isHidden() => {
                        QuitEvidence::HiddenWindowless
                    }
                    RecountPhase::WindowStateChanged => QuitEvidence::WindowStateChanged,
                    RecountPhase::FinalCheck(_) => unreachable!(),
                };
                quitter::schedule(
                    Rc::downgrade(self),
                    request.pid,
                    request.generation,
                    evidence,
                    delay,
                );
            }
            RecountPhase::FinalCheck(_) => {
                drop(watchers);
                self.finish_quit_after_recount(request.pid, request.generation, cg_count);
            }
        }
    }

    fn finish_quit_after_recount(
        self: &Rc<Self>,
        pid: libc::pid_t,
        generation: u64,
        cg_count: Option<usize>,
    ) {
        let watchers = self.watchers.borrow();
        let Some(watcher) = watchers.get(&pid) else {
            return;
        };
        match next_quit_step(
            &self.quit_snapshot(watcher, pid, generation),
            generation,
            Some(cg_count),
        ) {
            QuitStep::Cancel => return,
            QuitStep::Terminate => {}
            QuitStep::Recount => unreachable!(),
        }
        let pending_generation = self.bump_generation(watcher);
        let name = watcher
            .app
            .localizedName()
            .map(|n| n.to_string())
            .unwrap_or_default();
        tracing::info!(pid, "last window closed; requesting graceful termination");
        let ok = watcher.app.terminate();
        if !ok {
            tracing::warn!(pid, "termination request rejected");
            return;
        }
        if let Some(bundle_id) = watcher.app.bundleIdentifier() {
            self.pending_terminations.borrow_mut().insert(
                pid,
                PendingTermination {
                    bundle_id: bundle_id.to_string(),
                    name,
                    generation: pending_generation,
                    requested_at: Instant::now(),
                },
            );
            quitter::schedule_pending_expiry(
                Rc::downgrade(self),
                pid,
                pending_generation,
                PENDING_TERMINATION_TIMEOUT_SECS,
            );
        }
    }

    pub(crate) fn expire_pending_termination(&self, pid: libc::pid_t, generation: u64) {
        let mut pending = self.pending_terminations.borrow_mut();
        if pending
            .get(&pid)
            .is_some_and(|p| p.generation == generation)
        {
            pending.remove(&pid);
        }
    }

    fn bump_generation(&self, watcher: &Watcher) -> u64 {
        let generation = next_generation(&self.generation_nonce);
        watcher.generation.set(generation);
        generation
    }
}

pub(crate) fn catch_callback_panic(name: &str, callback: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)).is_err() {
        tracing::error!(name, "caught panic in framework callback");
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop_recount_timer();
        workspace::unsubscribe(&self.workspace_tokens.borrow());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> QuitSnapshot {
        QuitSnapshot {
            generation: 12,
            allowed: true,
            terminated: false,
            finished_launching: true,
            pending: false,
            space_change_recent: false,
        }
    }

    #[test]
    fn termination_requires_a_successful_independent_empty_cg_count() {
        assert_eq!(next_quit_step(&ready(), 12, None), QuitStep::Recount);
        assert_eq!(next_quit_step(&ready(), 12, Some(None)), QuitStep::Cancel);
        assert_eq!(
            next_quit_step(&ready(), 12, Some(Some(1))),
            QuitStep::Cancel
        );
        assert_eq!(
            next_quit_step(&ready(), 12, Some(Some(0))),
            QuitStep::Terminate
        );
    }

    #[test]
    fn new_window_events_cancel_stale_timers_and_worker_results() {
        for cg in [None, Some(None), Some(Some(0))] {
            assert_eq!(next_quit_step(&ready(), 11, cg), QuitStep::Cancel);
        }
    }

    #[test]
    fn configuration_lifecycle_and_pending_requests_are_rechecked_at_both_stages() {
        let cases = [
            QuitSnapshot {
                allowed: false,
                ..ready()
            },
            QuitSnapshot {
                terminated: true,
                ..ready()
            },
            QuitSnapshot {
                finished_launching: false,
                ..ready()
            },
            QuitSnapshot {
                pending: true,
                ..ready()
            },
        ];
        for snapshot in cases {
            assert_eq!(next_quit_step(&snapshot, 12, None), QuitStep::Cancel);
            assert_eq!(
                next_quit_step(&snapshot, 12, Some(Some(0))),
                QuitStep::Cancel
            );
        }
    }

    #[test]
    fn space_transition_cancels_pending_quit_checks_without_retry() {
        let snapshot = QuitSnapshot {
            space_change_recent: true,
            ..ready()
        };
        for cg in [None, Some(Some(0))] {
            assert_eq!(next_quit_step(&snapshot, 12, cg), QuitStep::Cancel);
            assert_eq!(next_quit_step(&snapshot, 11, cg), QuitStep::Cancel);
        }
    }

    #[test]
    fn space_changes_invalidate_every_app_and_repeated_switches() {
        let nonce = Cell::new(12);
        let apps = [Cell::new(11), Cell::new(12)];
        invalidate_generations(&nonce, apps.iter());
        assert_eq!((apps[0].get(), apps[1].get()), (13, 14));
        invalidate_generations(&nonce, apps.iter());
        assert_eq!((apps[0].get(), apps[1].get()), (15, 16));
        // A watcher created after a PID is reused cannot accept the old result.
        assert_eq!(next_generation(&nonce), 17);
    }

    #[test]
    fn generation_rollover_never_uses_the_uninitialized_zero_value() {
        let nonce = Cell::new(u64::MAX);
        assert_eq!(next_generation(&nonce), 1);
        assert_eq!(next_generation(&nonce), 2);
    }

    #[test]
    fn spaces_grace_interval_has_a_deterministic_boundary() {
        let now = Instant::now();
        assert!(!space_change_recent_at(None, now));
        assert!(space_change_recent_at(
            Some(now),
            now + Duration::from_millis(2999)
        ));
        assert!(!space_change_recent_at(
            Some(now),
            now + Duration::from_secs(3)
        ));
        assert!(space_change_recent_at(
            Some(now + Duration::from_secs(1)),
            now
        ));
    }

    #[test]
    fn close_during_space_change_cannot_queue_a_quit_after_grace_expires() {
        let switched_at = Instant::now();
        let close_event = switched_at + Duration::from_millis(2069);
        let delayed_check = close_event + Duration::from_millis(1053);

        for phase in [
            RecountPhase::WindowDestroyed,
            RecountPhase::WindowStateChanged,
        ] {
            assert!(
                RecountRequest::for_stable_space(
                    1,
                    12,
                    phase,
                    space_change_recent_at(Some(switched_at), close_event),
                )
                .is_none(),
                "must not queue {phase:?} during the Space transition"
            );
            assert!(
                RecountRequest::for_stable_space(
                    1,
                    12,
                    phase,
                    space_change_recent_at(Some(switched_at), delayed_check),
                )
                .is_some(),
                "a new {phase:?} after the Space transition must still work"
            );
        }
    }

    #[test]
    fn callback_panics_are_contained_and_later_callbacks_still_run() {
        catch_callback_panic("synthetic panic", || panic!("synthetic callback failure"));
        let completed = Cell::new(false);
        catch_callback_panic("next callback", || completed.set(true));
        assert!(completed.get());
    }

    #[test]
    fn weak_focus_events_do_not_gain_destroyed_window_privileges() {
        assert_eq!(
            QuitEvidence::WindowStateChanged.cg_policy(),
            counter::CgWindowPolicy::Conservative
        );
        assert_eq!(
            QuitEvidence::WindowDestroyed.cg_policy(),
            counter::CgWindowPolicy::Confirmed
        );
        assert_eq!(
            QuitEvidence::HiddenWindowless.cg_policy(),
            counter::CgWindowPolicy::Confirmed
        );
    }

    fn config(mode: FilterMode, apps: &[&str], enabled: bool) -> Config {
        Config {
            mode,
            enabled,
            apps: apps.iter().map(|s| s.to_string()).collect(),
            ..Config::default()
        }
    }

    #[test]
    fn whitelist_quits_only_listed() {
        let c = config(FilterMode::Whitelist, &["com.apple.TextEdit"], true);
        assert!(decide_quit(&c, Some("com.apple.TextEdit")));
        assert!(!decide_quit(&c, Some("org.mozilla.firefox")));
        assert!(decide_quit(&c, Some("com.apple.textedit")));
    }

    #[test]
    fn blacklist_quits_all_except_listed() {
        let c = config(FilterMode::Blacklist, &["org.mozilla.firefox"], true);
        assert!(!decide_quit(&c, Some("org.mozilla.firefox")));
        assert!(decide_quit(&c, Some("com.apple.TextEdit")));
    }

    #[test]
    fn disabled_never_quits() {
        let c = config(FilterMode::Blacklist, &[], false);
        assert!(!decide_quit(&c, Some("com.apple.TextEdit")));
    }

    #[test]
    fn hard_exclusions_always_win() {
        let c = config(FilterMode::Blacklist, &[], true);
        assert!(!decide_quit(&c, Some("com.apple.finder")));
        assert!(!decide_quit(&c, None));
    }

    #[test]
    fn keep_alive_apps_are_never_quit() {
        let mut c = config(FilterMode::Blacklist, &[], true);
        c.keep_alive_apps = vec!["com.hnc.Discord".into()];
        assert!(!decide_quit(&c, Some("com.hnc.discord")));
        // The exclusion holds even while keep-alive itself is toggled off.
        c.keep_alive_enabled = false;
        assert!(!decide_quit(&c, Some("com.hnc.Discord")));
        // Whitelist mode: being quit-listed does not override keep-alive.
        c.mode = FilterMode::Whitelist;
        c.apps = vec!["com.hnc.Discord".into()];
        assert!(!decide_quit(&c, Some("com.hnc.Discord")));
    }

    #[test]
    fn ordered_out_windows_only_count_as_closed_for_hidden_allowlisted_apps() {
        assert!(!ordered_out_blocks_quit_for(
            Some("com.hnc.Discord"),
            true,
            1
        ));
        assert!(ordered_out_blocks_quit_for(
            Some("com.hnc.Discord"),
            false,
            1
        ));
        assert!(ordered_out_blocks_quit_for(
            Some("com.example.App"),
            true,
            1
        ));
        assert!(!ordered_out_blocks_quit_for(
            Some("com.example.App"),
            false,
            0
        ));
    }
}
