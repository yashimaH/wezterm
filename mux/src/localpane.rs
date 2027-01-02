use crate::domain::DomainId;
use crate::pane::{
    CachePolicy, CloseReason, ForEachPaneLogicalLine, LogicalLine, Pane, PaneId, PaneTitleContext,
    PaneTitleInfo, Pattern, SearchResult, WithPaneLines,
};
use crate::renderable::*;
use crate::tmux::{TmuxDomain, TmuxDomainState};
use crate::{Domain, Mux, MuxNotification};
use anyhow::Error;
use async_trait::async_trait;
use config::keyassignment::ScrollbackEraseMode;
use config::{configuration, ExitBehavior, ExitBehaviorMessaging};
use fancy_regex::Regex;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use portable_pty::{Child, ChildKiller, ExitStatus, MasterPty, PtySize};
use procinfo::LocalProcessInfo;
use rangeset::RangeSet;
use smol::channel::{bounded, Receiver, TryRecvError};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::TryInto;
use std::io::{Result as IoResult, Write};
use std::ops::Range;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use termwiz::escape::csi::{Sgr, CSI};
use termwiz::escape::{Action, DeviceControlMode};
use termwiz::input::KeyboardEncoding;
use termwiz::surface::{Line, SequenceNo};
use url::Url;
use wezterm_dynamic::Value;
use wezterm_term::color::ColorPalette;
use wezterm_term::{
    Alert, AlertHandler, Clipboard, DownloadHandler, KeyCode, KeyModifiers, MouseEvent, Progress,
    SemanticZone, StableRowIndex, Terminal, TerminalConfiguration, TerminalSize,
};

const PROC_INFO_CACHE_TTL: Duration = Duration::from_millis(300);
/// Each refresh on Windows snapshots every process on the system.
const PROC_LIST_CACHE_TTL: Duration = if cfg!(windows) {
    Duration::from_secs(2)
} else {
    PROC_INFO_CACHE_TTL
};

#[derive(Debug)]
enum ProcessState {
    Running {
        child_waiter: Receiver<IoResult<ExitStatus>>,
        pid: Option<u32>,
        signaller: Box<dyn ChildKiller + Sync>,
        // Whether we've explicitly killed the child
        killed: bool,
    },
    DeadPendingClose {
        killed: bool,
    },
    Dead,
}

struct CachedProcInfo {
    root: LocalProcessInfo,
    updated: Instant,
    foreground: LocalProcessInfo,
    #[cfg(windows)]
    refresh: std::sync::Weak<RefreshTicket>,
}

impl CachedProcInfo {
    fn new(root: LocalProcessInfo) -> Self {
        // Windows doesn't have any job control or session concept,
        // so we infer that the equivalent to the process group
        // leader is the most recently spawned program running
        // in the console
        let mut youngest = &root;

        fn find_youngest<'a>(proc: &'a LocalProcessInfo, youngest: &mut &'a LocalProcessInfo) {
            if proc.start_time >= youngest.start_time {
                *youngest = proc;
            }

            for child in proc.children.values() {
                #[cfg(windows)]
                if child.console == 0 {
                    continue;
                }
                find_youngest(child, youngest);
            }
        }

        find_youngest(&root, &mut youngest);
        let mut foreground = youngest.clone();
        foreground.children.clear();

        Self {
            root,
            foreground,
            updated: Instant::now(),
            #[cfg(windows)]
            refresh: Default::default(),
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct RefreshTicket {
    // A synchronous lookup may supersede the worker, but the GUI still
    // needs to learn that the information it formatted has changed.
    changed_by_sync: AtomicBool,
}

#[cfg(windows)]
pub(crate) struct TitleRefresh {
    pane_id: PaneId,
    pid: u32,
    start_time: u64,
    ticket: Arc<RefreshTicket>,
}

#[cfg(windows)]
impl CachedProcInfo {
    fn queue_refresh(&mut self, pane_id: PaneId, context: &PaneTitleContext) {
        // Dropping a failed or cancelled request makes the cache retryable.
        if self.refresh.strong_count() == 0 {
            let ticket = Arc::new(RefreshTicket::default());
            self.refresh = Arc::downgrade(&ticket);
            context.pending.borrow_mut().push(TitleRefresh {
                pane_id,
                pid: self.root.pid,
                start_time: self.root.start_time,
                ticket,
            });
        }
    }

    fn title_changed(&self, next: &Self) -> bool {
        self.foreground.name != next.foreground.name
            || self.foreground.executable != next.foreground.executable
            || self.foreground.cwd != next.foreground.cwd
    }

    fn note_sync_refresh(&self, next: &Self) {
        if let Some(ticket) = self.refresh.upgrade() {
            if self.title_changed(next) {
                ticket.changed_by_sync.store(true, Ordering::Relaxed);
            }
        }
    }

    fn accept_refresh(&mut self, request: &TitleRefresh, next: Option<Self>) -> bool {
        if self.root.pid != request.pid || self.root.start_time != request.start_time {
            return false;
        }
        if !self.refresh.ptr_eq(&Arc::downgrade(&request.ticket)) {
            // Never overwrite a newer lookup. The cache lock serializes
            // this check with note_sync_refresh, even if the worker failed.
            return request
                .ticket
                .changed_by_sync
                .swap(false, Ordering::Relaxed);
        }
        let Some(next) = next else { return false };
        if self.root.pid != next.root.pid || self.root.start_time != next.root.start_time {
            return false;
        }
        let changed = self.title_changed(&next);
        *self = next;
        changed
    }
}

#[cfg(not(windows))]
impl PaneTitleContext {
    /// Only Windows defers title lookups.
    pub fn submit_refreshes(self) {}
}

#[cfg(windows)]
impl PaneTitleContext {
    /// Refresh the expired titles in the background. Windows whose titles
    /// changed are notified with `MuxNotification::WindowInvalidated`.
    pub fn submit_refreshes(self) {
        let requests = self.pending.into_inner();
        if requests.is_empty() {
            return;
        }
        // Submit one job to the blocking pool per update. The worker has
        // no references to panes and never holds a terminal or cache lock.
        promise::spawn::spawn_into_main_thread(async move {
            let results = smol::unblock(move || {
                let snapshot = procinfo::ProcessSnapshot::default();
                requests
                    .into_iter()
                    .map(|request| {
                        let next = snapshot.with_root_pid(request.pid).map(CachedProcInfo::new);
                        (request, next)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
            let Some(mux) = Mux::try_get() else { return };
            let mut windows = HashSet::new();
            for (request, next) in results {
                let Some(pane) = mux.get_pane(request.pane_id) else {
                    continue;
                };
                let Some(local) = pane.downcast_ref::<LocalPane>() else {
                    continue;
                };
                if local.publish_title_refresh(&request, next) {
                    if let Some((_, window_id, _)) = mux.resolve_pane_id(request.pane_id) {
                        windows.insert(window_id);
                    }
                }
            }
            for window_id in windows {
                mux.notify(MuxNotification::WindowInvalidated(window_id));
            }
        })
        .detach();
    }
}

/// This is a bit horrible; it can take 700us to tcgetpgrp, so if we have
/// 10 tabs open and run the mouse over them, hovering them each in turn,
/// we can spend 7ms per evaluation of the tab bar state on fetching those
/// pids alone, which can easily lead to stuttering when moving the mouse
/// over all of the tabs.
///
/// This implements a cache holding that fg process and the often queried
/// cwd and process path that allows for stale reads to proceed quickly
/// while the writes can happen in a background thread.
#[cfg(unix)]
#[derive(Clone)]
struct CachedLeaderInfo {
    updated: Instant,
    fd: std::os::fd::RawFd,
    pid: u32,
    path: Option<std::path::PathBuf>,
    current_working_dir: Option<std::path::PathBuf>,
    updating: bool,
}

#[cfg(unix)]
impl CachedLeaderInfo {
    fn new(fd: Option<std::os::fd::RawFd>) -> Self {
        let mut me = Self {
            updated: Instant::now(),
            fd: fd.unwrap_or(-1),
            pid: 0,
            path: None,
            current_working_dir: None,
            updating: false,
        };
        me.update();
        me
    }

    fn can_update(&self) -> bool {
        self.fd != -1 && !self.updating
    }

    fn update(&mut self) {
        self.pid = unsafe { libc::tcgetpgrp(self.fd) } as u32;
        if self.pid > 0 {
            self.path = LocalProcessInfo::executable_path(self.pid);
            self.current_working_dir = LocalProcessInfo::current_working_dir(self.pid);
        } else {
            self.path.take();
            self.current_working_dir.take();
        }
        self.updated = Instant::now();
        self.updating = false;
    }

    fn expired(&self) -> bool {
        self.updated.elapsed() > PROC_INFO_CACHE_TTL
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LocalPaneConnectionState {
    Connecting,
    Connected,
}

pub struct LocalPane {
    pane_id: PaneId,
    terminal: Mutex<Terminal>,
    process: Mutex<ProcessState>,
    pty: Mutex<Box<dyn MasterPty>>,
    writer: Mutex<Box<dyn Write + Send>>,
    domain_id: DomainId,
    tmux_domain: Mutex<Option<Arc<TmuxDomainState>>>,
    proc_list: Mutex<Option<CachedProcInfo>>,
    #[cfg(unix)]
    leader: Arc<Mutex<Option<CachedLeaderInfo>>>,
    command_description: String,
}

#[async_trait(?Send)]
impl Pane for LocalPane {
    fn pane_id(&self) -> PaneId {
        self.pane_id
    }

    fn get_metadata(&self) -> Value {
        #[allow(unused_mut)]
        let mut map: BTreeMap<Value, Value> = BTreeMap::new();

        #[cfg(unix)]
        if let Some(tio) = self.pty.lock().get_termios() {
            use nix::sys::termios::LocalFlags;
            // Detect whether we might be in password input mode.
            // If local echo is disabled and canonical input mode
            // is enabled, then we assume that we're in some kind
            // of password-entry mode.
            let pw_input = !tio.local_flags.contains(LocalFlags::ECHO)
                && tio.local_flags.contains(LocalFlags::ICANON);
            map.insert(
                Value::String("password_input".to_string()),
                Value::Bool(pw_input),
            );
        }

        Value::Object(map.into())
    }

    fn get_cursor_position(&self) -> StableCursorPosition {
        let mut cursor = terminal_get_cursor_position(&mut self.terminal.lock());
        if self.tmux_domain.lock().is_some() {
            cursor.visibility = termwiz::surface::CursorVisibility::Hidden;
        }
        cursor
    }

    fn get_keyboard_encoding(&self) -> KeyboardEncoding {
        if self.tmux_domain.lock().is_some() {
            KeyboardEncoding::Xterm
        } else {
            self.terminal.lock().get_keyboard_encoding()
        }
    }

    fn get_current_seqno(&self) -> SequenceNo {
        self.terminal.lock().current_seqno()
    }

    fn get_changed_since(
        &self,
        lines: Range<StableRowIndex>,
        seqno: SequenceNo,
    ) -> RangeSet<StableRowIndex> {
        terminal_get_dirty_lines(&mut self.terminal.lock(), lines, seqno)
    }

    fn for_each_logical_line_in_stable_range_mut(
        &self,
        lines: Range<StableRowIndex>,
        for_line: &mut dyn ForEachPaneLogicalLine,
    ) {
        terminal_for_each_logical_line_in_stable_range_mut(
            &mut self.terminal.lock(),
            lines,
            for_line,
        );
    }

    fn with_lines_mut(&self, lines: Range<StableRowIndex>, with_lines: &mut dyn WithPaneLines) {
        terminal_with_lines_mut(&mut self.terminal.lock(), lines, with_lines)
    }

    fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
        crate::pane::impl_get_lines_via_with_lines(self, lines)
    }

    fn get_logical_lines(&self, lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
        crate::pane::impl_get_logical_lines_via_get_lines(self, lines)
    }

    fn get_dimensions(&self) -> RenderableDimensions {
        terminal_get_dimensions(&mut self.terminal.lock())
    }

    fn copy_user_vars(&self) -> HashMap<String, String> {
        self.terminal.lock().user_vars().clone()
    }

    fn exit_behavior(&self) -> Option<ExitBehavior> {
        // If we are ssh, and we've not yet fully connected,
        // then override exit_behavior so that we can show
        // connection issues
        let mut pty = self.pty.lock();
        let is_ssh_connecting = pty
            .downcast_mut::<crate::ssh::WrappedSshPty>()
            .map(|s| s.is_connecting())
            .unwrap_or(false);
        let is_failed_spawn = pty.is::<crate::domain::FailedSpawnPty>();

        if is_ssh_connecting || is_failed_spawn {
            Some(ExitBehavior::CloseOnCleanExit)
        } else {
            None
        }
    }

    fn kill(&self) {
        let mut proc = self.process.lock();
        log::debug!(
            "killing process in pane {}, state is {:?}",
            self.pane_id,
            proc
        );
        match &mut *proc {
            ProcessState::Running {
                signaller, killed, ..
            } => {
                let _ = signaller.kill();
                *killed = true;
            }
            ProcessState::DeadPendingClose { killed } => {
                *killed = true;
            }
            _ => {}
        }
    }

    fn is_dead(&self) -> bool {
        let mut proc = self.process.lock();

        const EXIT_BEHAVIOR: &str = "This message is shown because \
            \x1b]8;;https://wezterm.org/\
            config/lua/config/exit_behavior.html\
            \x1b\\exit_behavior\x1b]8;;\x1b\\";

        let mut terse = String::new();
        let mut brief = String::new();
        let mut trailer = String::new();
        let cmd = &self.command_description;

        match &mut *proc {
            ProcessState::Running {
                child_waiter,
                killed,
                ..
            } => {
                let status = match child_waiter.try_recv() {
                    Ok(Ok(s)) => Some(s),
                    Err(TryRecvError::Empty) => None,
                    _ => Some(ExitStatus::with_exit_code(1)),
                };

                if let Some(status) = status {
                    let success = match status.success() {
                        true => true,
                        false => configuration()
                            .clean_exit_codes
                            .contains(&status.exit_code()),
                    };

                    match (
                        self.exit_behavior()
                            .unwrap_or_else(|| configuration().exit_behavior),
                        success,
                        killed,
                    ) {
                        (ExitBehavior::Close, _, _) => *proc = ProcessState::Dead,
                        (ExitBehavior::CloseOnCleanExit, false, _) => {
                            brief = format!("⚠️  Process {cmd} didn't exit cleanly");
                            terse = format!("{status}.");
                            trailer = format!("{EXIT_BEHAVIOR}=\"CloseOnCleanExit\"");

                            *proc = ProcessState::DeadPendingClose { killed: false }
                        }
                        (ExitBehavior::CloseOnCleanExit, ..) => *proc = ProcessState::Dead,
                        (ExitBehavior::Hold, success, false) => {
                            trailer = format!("{EXIT_BEHAVIOR}=\"Hold\"");

                            if success {
                                brief = format!("👍 Process {cmd} completed.");
                                terse = "done".to_string();
                            } else {
                                brief = format!("⚠️  Process {cmd} didn't exit cleanly");
                                terse = format!("{status}");
                            }
                            *proc = ProcessState::DeadPendingClose { killed: false }
                        }
                        (ExitBehavior::Hold, _, true) => *proc = ProcessState::Dead,
                    }
                    log::debug!("child terminated, new state is {:?}", proc);
                }
            }
            ProcessState::DeadPendingClose { killed } => {
                if *killed {
                    *proc = ProcessState::Dead;
                    log::debug!("child state -> {:?}", proc);
                }
            }
            ProcessState::Dead => {}
        }

        let mut notify = None;
        if !terse.is_empty() {
            match configuration().exit_behavior_messaging {
                ExitBehaviorMessaging::Verbose => {
                    if terse == "done" {
                        notify = Some(format!("\r\n{brief}\r\n{trailer}"));
                    } else {
                        notify = Some(format!("\r\n{brief}\r\n{terse}\r\n{trailer}"));
                    }
                }
                ExitBehaviorMessaging::Brief => {
                    if terse == "done" {
                        notify = Some(format!("\r\n{brief}"));
                    } else {
                        notify = Some(format!("\r\n{brief}\r\n{terse}"));
                    }
                }
                ExitBehaviorMessaging::Terse => {
                    notify = Some(format!("\r\n[{terse}]"));
                }
                ExitBehaviorMessaging::None => {}
            }
        }

        if let Some(notify) = notify {
            emit_output_for_pane(self.pane_id, &notify);
        }

        match &*proc {
            ProcessState::Running { .. } => false,
            ProcessState::DeadPendingClose { .. } => false,
            ProcessState::Dead => true,
        }
    }

    fn set_clipboard(&self, clipboard: &Arc<dyn Clipboard>) {
        self.terminal.lock().set_clipboard(clipboard);
    }

    fn set_download_handler(&self, handler: &Arc<dyn DownloadHandler>) {
        self.terminal.lock().set_download_handler(handler);
    }

    fn set_config(&self, config: Arc<dyn TerminalConfiguration>) {
        self.terminal.lock().set_config(config);
    }

    fn get_config(&self) -> Option<Arc<dyn TerminalConfiguration>> {
        Some(self.terminal.lock().get_config())
    }

    fn perform_actions(&self, actions: Vec<termwiz::escape::Action>) {
        self.terminal.lock().perform_actions(actions)
    }

    fn perform_actions_interruptibly(&self, actions: Vec<termwiz::escape::Action>) {
        let mut terminal = self.terminal.lock();
        for slice in crate::output::slice_actions(actions) {
            // Each call gets its own sequence number, so a reader that got in
            // between can tell what changed since then
            terminal.perform_actions(slice);
            if crate::output::UrgentRead::is_pending() {
                MutexGuard::bump(&mut terminal);
            }
        }
    }

    fn mouse_event(&self, event: MouseEvent) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        self.terminal.lock().mouse_event(event)
    }

    fn key_down(&self, key: KeyCode, mods: KeyModifiers) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        if self.tmux_domain.lock().is_some() {
            log::trace!("key: {:?}", key);
            if key == KeyCode::Char('q') {
                self.terminal.lock().send_paste("detach\n")?;
            }
            return Ok(());
        } else {
            self.terminal.lock().key_down(key, mods)
        }
    }

    fn key_up(&self, key: KeyCode, mods: KeyModifiers) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        self.terminal.lock().key_up(key, mods)
    }

    fn resize(&self, size: TerminalSize) -> Result<(), Error> {
        self.pty.lock().resize(PtySize {
            rows: size.rows.try_into()?,
            cols: size.cols.try_into()?,
            pixel_width: size.pixel_width.try_into()?,
            pixel_height: size.pixel_height.try_into()?,
        })?;
        self.terminal.lock().resize(size);
        Ok(())
    }

    fn writer(&self) -> MappedMutexGuard<'_, dyn std::io::Write> {
        Mux::get().record_input_for_current_identity();
        MutexGuard::map(self.writer.lock(), |writer| {
            let w: &mut dyn std::io::Write = writer;
            w
        })
    }

    fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>> {
        Ok(Some(self.pty.lock().try_clone_reader()?))
    }

    fn send_paste(&self, text: &str) -> Result<(), Error> {
        Mux::get().record_input_for_current_identity();
        if self.tmux_domain.lock().is_some() {
            Ok(())
        } else {
            self.terminal.lock().send_paste(text)
        }
    }

    fn get_title(&self) -> String {
        let title = self.terminal.lock().get_title().to_string();
        // Callers such as the mux server and Lua have no way to learn that a
        // background refresh completed, so give them an up to date name.
        self.resolve_title(title, None)
    }

    fn get_title_info(&self, context: &PaneTitleContext) -> PaneTitleInfo {
        let mut info = {
            let terminal = self.terminal.lock();
            PaneTitleInfo {
                title: terminal.get_title().to_string(),
                has_unseen_output: terminal.has_unseen_output(),
                user_vars: terminal.user_vars().clone(),
                progress: terminal.get_progress(),
            }
        };
        // Looking up the foreground process must not hold the terminal lock.
        info.title = self.resolve_title(info.title, Some(context));
        info
    }

    fn get_progress(&self) -> Progress {
        self.terminal.lock().get_progress()
    }

    fn palette(&self) -> ColorPalette {
        self.terminal.lock().palette()
    }

    fn domain_id(&self) -> DomainId {
        self.domain_id
    }

    fn erase_scrollback(&self, erase_mode: ScrollbackEraseMode) {
        match erase_mode {
            ScrollbackEraseMode::ScrollbackOnly => {
                self.terminal.lock().erase_scrollback();
            }
            ScrollbackEraseMode::ScrollbackAndViewport => {
                self.terminal.lock().erase_scrollback_and_viewport();
            }
        }
    }

    fn focus_changed(&self, focused: bool) {
        self.terminal.lock().focus_changed(focused);
    }

    fn has_unseen_output(&self) -> bool {
        self.terminal.lock().has_unseen_output()
    }

    fn is_mouse_grabbed(&self) -> bool {
        if self.tmux_domain.lock().is_some() {
            false
        } else {
            self.terminal.lock().is_mouse_grabbed()
        }
    }

    fn is_alt_screen_active(&self) -> bool {
        if self.tmux_domain.lock().is_some() {
            false
        } else {
            self.terminal.lock().is_alt_screen_active()
        }
    }

    fn get_current_working_dir(&self, policy: CachePolicy) -> Option<Url> {
        self.terminal
            .lock()
            .get_current_dir()
            .cloned()
            .or_else(|| self.divine_current_working_dir(policy))
    }

    fn tty_name(&self) -> Option<String> {
        #[cfg(unix)]
        {
            let name = self.pty.lock().tty_name()?;
            Some(name.to_string_lossy().into_owned())
        }

        #[cfg(windows)]
        {
            None
        }
    }

    fn get_foreground_process_info(&self, policy: CachePolicy) -> Option<LocalProcessInfo> {
        #[cfg(unix)]
        if let Some(pid) = self.pty.lock().process_group_leader() {
            return LocalProcessInfo::with_root_pid(pid as u32);
        }

        self.divine_foreground_process(policy)
    }

    fn get_foreground_process_name(&self, policy: CachePolicy) -> Option<String> {
        #[cfg(unix)]
        {
            let leader = self.get_leader(policy);
            if let Some(path) = &leader.path {
                return Some(path.to_string_lossy().to_string());
            }
            return None;
        }

        #[cfg(windows)]
        if let Some(fg) = self.divine_foreground_process(policy) {
            return Some(fg.executable.to_string_lossy().to_string());
        }

        #[allow(unreachable_code)]
        None
    }

    fn can_close_without_prompting(&self, _reason: CloseReason) -> bool {
        if let Some(info) = self.divine_process_list(CachePolicy::FetchImmediate) {
            log::trace!(
                "can_close_without_prompting? procs in pane {:#?}",
                info.root
            );

            let hook_result = config::run_immediate_with_lua_config(|lua| {
                let lua = match lua {
                    Some(lua) => lua,
                    None => return Ok(None),
                };
                let v = config::lua::emit_sync_callback(
                    &*lua,
                    ("mux-is-process-stateful".to_string(), (info.root.clone())),
                )?;
                match v {
                    mlua::Value::Nil => Ok(None),
                    mlua::Value::Boolean(v) => Ok(Some(v)),
                    _ => Ok(None),
                }
            });

            fn default_stateful_check(proc_list: &LocalProcessInfo) -> bool {
                // Fig uses `figterm` a pseudo terminal for a lot of functionality, it runs between
                // the shell and terminal. Unfortunately it is typically named `<shell> (figterm)`,
                // which prevents the statuful check from passing. This strips the suffix from the
                // process name to allow the check to pass.
                let names = proc_list
                    .flatten_to_exe_names()
                    .into_iter()
                    .map(|s| match s.strip_suffix(" (figterm)") {
                        Some(s) => s.into(),
                        None => s,
                    })
                    .collect::<HashSet<_>>();

                let skip = configuration()
                    .skip_close_confirmation_for_processes_named
                    .iter()
                    .cloned()
                    .collect::<HashSet<_>>();

                if !names.is_subset(&skip) {
                    // There are other processes running than are listed,
                    // so we consider this to be stateful
                    return true;
                }
                false
            }

            let is_stateful = match hook_result {
                Ok(None) => default_stateful_check(&info.root),
                Ok(Some(s)) => s,
                Err(err) => {
                    log::error!(
                        "Error while running mux-is-process-stateful \
                         hook: {:#}, falling back to default behavior",
                        err
                    );
                    default_stateful_check(&info.root)
                }
            };

            !is_stateful
        } else {
            #[cfg(unix)]
            {
                // If the process is dead but exit_behavior is holding the
                // window, we don't need to prompt to confirm closing.
                // That is detectable as no longer having a process group leader.
                if self.pty.lock().process_group_leader().is_none() {
                    return true;
                }
            }

            false
        }
    }

    fn get_semantic_zones(&self) -> anyhow::Result<Vec<SemanticZone>> {
        let mut term = self.terminal.lock();
        term.get_semantic_zones()
    }

    async fn search(
        &self,
        pattern: Pattern,
        range: Range<StableRowIndex>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        let term = self.terminal.lock();
        let screen = term.screen();

        enum CompiledPattern {
            CaseSensitiveString(String),
            CaseInSensitiveString(String),
            Regex(Regex),
        }

        let pattern = match pattern {
            Pattern::CaseSensitiveString(s) => CompiledPattern::CaseSensitiveString(s),
            Pattern::CaseInSensitiveString(s) => {
                // normalize the case so we match everything lowercase
                CompiledPattern::CaseInSensitiveString(s.to_lowercase())
            }
            Pattern::CaseSmartString(s) => {
                if s.chars().any(|c| c.is_uppercase()) {
                    CompiledPattern::CaseSensitiveString(s)
                } else {
                    // normalize the case so we match everything lowercase
                    CompiledPattern::CaseInSensitiveString(s.to_lowercase())
                }
            }
            Pattern::Regex(r) => CompiledPattern::Regex(Regex::new(&r)?),
        };

        let mut results = vec![];
        let mut uniq_matches: HashMap<String, usize> = HashMap::new();

        screen.for_each_logical_line_in_stable_range(range, |sr, lines| {
            if let Some(limit) = limit {
                if results.len() == limit as usize {
                    // We've reach the limit, stop iteration.
                    return false;
                }
            }

            if lines.is_empty() {
                // Nothing to do on this iteration, carry on with the next.
                return true;
            }
            let haystack = if lines.len() == 1 {
                lines[0].as_str()
            } else {
                let mut s = String::new();
                for line in lines {
                    s.push_str(&line.as_str());
                }
                Cow::Owned(s)
            };
            let stable_idx = sr.start;

            if haystack.is_empty() {
                return true;
            }

            let haystack = match &pattern {
                CompiledPattern::CaseInSensitiveString(_) => Cow::Owned(haystack.to_lowercase()),
                _ => haystack,
            };
            let mut coords = None;

            match &pattern {
                CompiledPattern::CaseInSensitiveString(s)
                | CompiledPattern::CaseSensitiveString(s) => {
                    for (idx, s) in haystack.match_indices(s) {
                        found_match(
                            s,
                            idx,
                            lines,
                            stable_idx,
                            &mut uniq_matches,
                            &mut coords,
                            &mut results,
                        );
                    }
                }
                CompiledPattern::Regex(re) => {
                    // Allow for the regex to contain captures
                    for capture_res in re.captures_iter(&haystack) {
                        match capture_res {
                            Ok(c) => {
                                // Look for the captures in reverse order, as index==0 is
                                // the whole matched string.  We can't just call
                                // `c.iter().rev()` as the capture iterator isn't double-ended.
                                for idx in (0..c.len()).rev() {
                                    if let Some(m) = c.get(idx) {
                                        found_match(
                                            m.as_str(),
                                            m.start(),
                                            lines,
                                            stable_idx,
                                            &mut uniq_matches,
                                            &mut coords,
                                            &mut results,
                                        );
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                // On errors like max backtracking limit reached, fancy_regex does
                                // NOT advance the iterator position, so silently ignoring Err
                                // would loop forever.
                                log::warn!("line {stable_idx} search error: {err}");
                                log::warn!("stopping collecting matches on line {stable_idx}");
                                break;
                            }
                        }
                    }
                }
            }

            // Keep iterating
            true
        });

        #[derive(Copy, Clone, Debug)]
        struct Coord {
            byte_idx: usize,
            grapheme_idx: usize,
            stable_row: StableRowIndex,
        }

        fn found_match(
            text: &str,
            byte_idx: usize,
            lines: &[&Line],
            stable_idx: StableRowIndex,
            uniq_matches: &mut HashMap<String, usize>,
            coords: &mut Option<Vec<Coord>>,
            results: &mut Vec<SearchResult>,
        ) {
            if coords.is_none() {
                coords.replace(make_coords(lines, stable_idx));
            }
            let coords = coords.as_ref().unwrap();

            let match_id = match uniq_matches.get(text).copied() {
                Some(id) => id,
                None => {
                    let id = uniq_matches.len();
                    uniq_matches.insert(text.to_owned(), id);
                    id
                }
            };
            let (start_x, start_y) = haystack_idx_to_coord(byte_idx, coords);
            let (end_x, end_y) = haystack_idx_to_coord(byte_idx + text.len(), coords);
            results.push(SearchResult {
                start_x,
                start_y,
                end_x,
                end_y,
                match_id,
            });
        }

        fn make_coords(lines: &[&Line], stable_row: StableRowIndex) -> Vec<Coord> {
            let mut byte_idx = 0;
            let mut coords = vec![];

            for (row_idx, line) in lines.iter().enumerate() {
                for cell in line.visible_cells() {
                    coords.push(Coord {
                        byte_idx,
                        grapheme_idx: cell.cell_index(),
                        stable_row: stable_row + row_idx as StableRowIndex,
                    });
                    byte_idx += cell.str().len();
                }
            }

            coords
        }

        fn haystack_idx_to_coord(idx: usize, coords: &[Coord]) -> (usize, StableRowIndex) {
            let c = coords
                .binary_search_by(|ele| ele.byte_idx.cmp(&idx))
                .or_else(|i| -> Result<usize, usize> { Ok(i) })
                .unwrap();
            let coord = coords.get(c).map(|c| *c).unwrap_or_else(|| {
                let last = coords.last().unwrap();
                Coord {
                    grapheme_idx: last.grapheme_idx + 1,
                    ..*last
                }
            });
            (coord.grapheme_idx, coord.stable_row)
        }

        Ok(results)
    }
}

struct LocalPaneDCSHandler {
    pane_id: PaneId,
    tmux_domain: Option<Arc<TmuxDomainState>>,
}

pub(crate) fn emit_output_for_pane(pane_id: PaneId, message: &str) {
    let mut parser = termwiz::escape::parser::Parser::new();
    let mut actions = vec![Action::CSI(CSI::Sgr(Sgr::Reset))];
    parser.parse(message.as_bytes(), |action| actions.push(action));

    promise::spawn::spawn_into_main_thread(async move {
        let mux = Mux::get();
        if let Some(pane) = mux.get_pane(pane_id) {
            pane.perform_actions(actions);
            mux.notify(MuxNotification::PaneOutput(pane_id));
        }
    })
    .detach();
}

impl wezterm_term::DeviceControlHandler for LocalPaneDCSHandler {
    fn handle_device_control(&mut self, control: termwiz::escape::DeviceControlMode) {
        match control {
            DeviceControlMode::Enter(mode) => {
                if !mode.ignored_extra_intermediates
                    && mode.params.len() == 1
                    && mode.params[0] == 1000
                    && mode.intermediates.is_empty()
                {
                    log::info!("tmux -CC mode requested");

                    // Create a new domain to host these tmux tabs
                    let domain = TmuxDomain::new(self.pane_id);
                    let tmux_domain = Arc::clone(&domain.inner);

                    let domain: Arc<dyn Domain> = Arc::new(domain);
                    let mux = Mux::get();
                    mux.add_domain(&domain);

                    if let Some(pane) = mux.get_pane(self.pane_id) {
                        let pane = pane.downcast_ref::<LocalPane>().unwrap();
                        pane.tmux_domain.lock().replace(Arc::clone(&tmux_domain));

                        emit_output_for_pane(
                            self.pane_id,
                            "\r\n[This pane is running tmux control mode. Press q to detach]",
                        );
                    }

                    self.tmux_domain.replace(tmux_domain);

                // TODO: do we need to proactively list available tabs here?
                // if so we should arrange to call domain.attach() and make
                // it do the right thing.
                } else if configuration().log_unknown_escape_sequences {
                    log::warn!("unknown DeviceControlMode::Enter {:?}", mode,);
                }
            }
            DeviceControlMode::Exit => {
                if let Some(tmux) = self.tmux_domain.take() {
                    let mux = Mux::get();
                    if let Some(pane) = mux.get_pane(self.pane_id) {
                        let pane = pane.downcast_ref::<LocalPane>().unwrap();
                        pane.tmux_domain.lock().take();
                    }
                    mux.domain_was_detached(tmux.domain_id);
                }
            }
            DeviceControlMode::Data(c) => {
                if configuration().log_unknown_escape_sequences {
                    log::warn!(
                        "unhandled DeviceControlMode::Data {:x} {}",
                        c,
                        (c as char).escape_debug()
                    );
                }
            }
            DeviceControlMode::TmuxEvents(events) => {
                if let Some(tmux) = self.tmux_domain.as_ref() {
                    tmux.advance(events);
                } else {
                    log::warn!("unhandled DeviceControlMode::TmuxEvents {:?}", &events);
                }
            }
            _ => {
                if configuration().log_unknown_escape_sequences {
                    log::warn!("unhandled: {:?}", control);
                }
            }
        }
    }
}

struct LocalPaneNotifHandler {
    pane_id: PaneId,
}

impl AlertHandler for LocalPaneNotifHandler {
    fn alert(&mut self, alert: Alert) {
        let pane_id = self.pane_id;
        promise::spawn::spawn_into_main_thread(async move {
            let mux = Mux::get();
            match &alert {
                Alert::WindowTitleChanged(title) => {
                    if let Some((_domain, window_id, _tab_id)) = mux.resolve_pane_id(pane_id) {
                        if let Some(mut window) = mux.get_window_mut(window_id) {
                            window.set_title(title);
                        }
                    }
                }
                Alert::TabTitleChanged(title) => {
                    if let Some((_domain, _window_id, tab_id)) = mux.resolve_pane_id(pane_id) {
                        if let Some(tab) = mux.get_tab(tab_id) {
                            tab.set_title(title.as_deref().unwrap_or(""));
                        }
                    }
                }
                _ => {}
            }

            mux.notify(MuxNotification::Alert { pane_id, alert });
        })
        .detach();
    }
}

/// This is a little gross; on some systems, our pipe reader will continue
/// to be blocked in read even after the child process has died.
/// We need to wake up and notice that the child terminated in order
/// for our state to wind down.
/// This block schedules a background thread to wait for the child
/// to terminate, and then nudge the muxer to check for dead processes.
/// Without this, typing `exit` in `cmd.exe` would keep the pane around
/// until something else triggered the mux to prune dead processes.
fn split_child(
    mut process: Box<dyn Child>,
) -> (
    Receiver<IoResult<ExitStatus>>,
    Box<dyn ChildKiller + Sync>,
    Option<u32>,
) {
    let pid = process.process_id();
    let signaller = process.clone_killer();

    let (tx, rx) = bounded(1);

    std::thread::spawn(move || {
        let status = process.wait();
        tx.try_send(status).ok();
        promise::spawn::spawn_into_main_thread(async move {
            let mux = Mux::get();
            mux.prune_dead_windows();
        })
        .detach();
    });

    (rx, signaller, pid)
}

impl LocalPane {
    fn resolve_title(&self, title: String, _context: Option<&PaneTitleContext>) -> String {
        // Prefer the process basename to the default pane title.
        if title == "wezterm" {
            #[cfg(windows)]
            if let Some(info) = self.divine_process_list_with(CachePolicy::AllowStale, _context) {
                if !info.foreground.name.is_empty() {
                    return info.foreground.name.clone();
                }
            }
            #[cfg(not(windows))]
            if let Some(proc_name) = self.get_foreground_process_name(CachePolicy::AllowStale) {
                if let Some(name) = std::path::Path::new(&proc_name).file_name() {
                    return name.to_string_lossy().to_string();
                }
            }
        }
        title
    }

    pub fn new(
        pane_id: PaneId,
        mut terminal: Terminal,
        process: Box<dyn Child + Send>,
        pty: Box<dyn MasterPty>,
        writer: Box<dyn Write + Send>,
        domain_id: DomainId,
        command_description: String,
    ) -> Self {
        let (process, signaller, pid) = split_child(process);

        terminal.set_device_control_handler(Box::new(LocalPaneDCSHandler {
            pane_id,
            tmux_domain: None,
        }));
        terminal.set_notification_handler(Box::new(LocalPaneNotifHandler { pane_id }));

        Self {
            pane_id,
            terminal: Mutex::new(terminal),
            process: Mutex::new(ProcessState::Running {
                child_waiter: process,
                pid,
                signaller,
                killed: false,
            }),
            pty: Mutex::new(pty),
            writer: Mutex::new(writer),
            domain_id,
            tmux_domain: Mutex::new(None),
            proc_list: Mutex::new(None),
            #[cfg(unix)]
            leader: Arc::new(Mutex::new(None)),
            command_description,
        }
    }

    #[cfg(unix)]
    fn get_leader(&self, policy: CachePolicy) -> CachedLeaderInfo {
        let mut leader = self.leader.lock();

        if policy == CachePolicy::FetchImmediate {
            leader.replace(CachedLeaderInfo::new(self.pty.lock().as_raw_fd()));
        } else if let Some(info) = leader.as_mut() {
            // If stale, queue up some work in another thread to update.
            // Right now, we'll return the stale data.
            if info.expired() && info.can_update() {
                info.updating = true;
                let leader_ref = Arc::clone(&self.leader);
                std::thread::spawn(move || {
                    let mut leader = leader_ref.lock();
                    if let Some(leader) = leader.as_mut() {
                        leader.update();
                    }
                });
            }
        } else {
            leader.replace(CachedLeaderInfo::new(self.pty.lock().as_raw_fd()));
        }

        (*leader).clone().unwrap()
    }

    fn divine_current_working_dir(&self, policy: CachePolicy) -> Option<Url> {
        #[cfg(unix)]
        {
            let leader = self.get_leader(policy);
            if let Some(path) = &leader.current_working_dir {
                return Url::from_directory_path(path).ok();
            }
            return None;
        }

        #[cfg(windows)]
        if let Some(fg) = self.divine_foreground_process(policy) {
            return Url::from_directory_path(fg.cwd).ok();
        }

        #[allow(unreachable_code)]
        None
    }

    fn divine_process_list(
        &self,
        policy: CachePolicy,
    ) -> Option<MappedMutexGuard<'_, CachedProcInfo>> {
        self.divine_process_list_with(policy, None)
    }

    #[cfg(windows)]
    fn publish_title_refresh(&self, request: &TitleRefresh, next: Option<CachedProcInfo>) -> bool {
        let process = self.process.lock();
        if !matches!(&*process, ProcessState::Running {
            pid: Some(pid), child_waiter, killed: false, ..
        } if *pid == request.pid && child_waiter.is_empty())
        {
            return false;
        }
        self.proc_list
            .lock()
            .as_mut()
            .is_some_and(|info| info.accept_refresh(request, next))
    }

    fn divine_process_list_with(
        &self,
        policy: CachePolicy,
        _titles: Option<&PaneTitleContext>,
    ) -> Option<MappedMutexGuard<'_, CachedProcInfo>> {
        if let ProcessState::Running { pid: Some(pid), .. } = &*self.process.lock() {
            let mut proc_list = self.proc_list.lock();
            let expired = policy == CachePolicy::FetchImmediate
                || proc_list
                    .as_ref()
                    .map(|info| info.updated.elapsed() > PROC_LIST_CACHE_TTL)
                    .unwrap_or(true);

            if expired {
                #[cfg(windows)]
                if let (CachePolicy::AllowStale, Some(context), Some(info)) =
                    (policy, _titles, proc_list.as_mut())
                {
                    if info.root.start_time != 0 {
                        info.queue_refresh(self.pane_id, context);
                        return Some(MutexGuard::map(proc_list, |info| info.as_mut().unwrap()));
                    }
                }

                // First use and standalone titles need a real name. An immediate
                // lookup must bypass even a snapshot taken earlier in this batch.
                #[cfg(windows)]
                let root = match (policy, _titles) {
                    (CachePolicy::AllowStale, Some(context)) => {
                        context.processes.with_root_pid(*pid)
                    }
                    _ => LocalProcessInfo::with_root_pid(*pid),
                }?;
                #[cfg(not(windows))]
                let root = LocalProcessInfo::with_root_pid(*pid)?;
                let next = CachedProcInfo::new(root);
                #[cfg(windows)]
                if let Some(previous) = proc_list.as_ref() {
                    previous.note_sync_refresh(&next);
                }
                proc_list.replace(next);
                log::trace!("CachedProcInfo updated");
            }

            return Some(MutexGuard::map(proc_list, |info| info.as_mut().unwrap()));
        }
        None
    }

    #[allow(dead_code)]
    fn divine_foreground_process(&self, policy: CachePolicy) -> Option<LocalProcessInfo> {
        #[cfg(windows)]
        if policy == CachePolicy::AllowStale && promise::spawn::is_scheduler_configured() {
            // A standalone process lookup can share the title refresh ticket.
            // Release the cache lock before submitting the one-pane batch.
            let context = PaneTitleContext::default();
            let foreground = self
                .divine_process_list_with(policy, Some(&context))?
                .foreground
                .clone();
            context.submit_refreshes();
            return Some(foreground);
        }

        self.divine_process_list(policy)
            .map(|info| info.foreground.clone())
    }
}

impl Drop for LocalPane {
    fn drop(&mut self) {
        // Avoid lingering zombies if we can, but don't block forever.
        // <https://github.com/wezterm/wezterm/issues/558>
        if let ProcessState::Running { signaller, .. } = &mut *self.process.lock() {
            let _ = signaller.kill();
        }
    }
}

#[cfg(all(windows, test))]
mod title_refresh_tests {
    use super::*;

    fn info(name: &str, start_time: u64) -> CachedProcInfo {
        CachedProcInfo::new(LocalProcessInfo {
            pid: std::process::id(),
            ppid: 1,
            name: name.into(),
            start_time,
            executable: Default::default(),
            argv: vec![],
            cwd: Default::default(),
            status: procinfo::LocalProcessStatus::Run,
            children: HashMap::new(),
            console: 1,
        })
    }

    #[test]
    fn title_fields_share_the_pending_lookup() {
        let _lock = crate::test::TEST_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let pane = test_pane();
        let mut expired = info("old.exe", 1);
        expired.foreground.executable = r"C:\old.exe".into();
        expired.foreground.cwd = r"C:\old".into();
        expired.updated = Instant::now() - PROC_LIST_CACHE_TTL * 2;
        pane.proc_list.lock().replace(expired);

        let context = PaneTitleContext::default();
        assert_eq!(pane.get_title_info(&context).title, "old.exe");
        let request = context.pending.borrow_mut().pop().unwrap();
        assert_eq!(
            pane.get_foreground_process_name(CachePolicy::AllowStale)
                .as_deref(),
            Some(r"C:\old.exe")
        );
        assert_eq!(
            pane.get_current_working_dir(CachePolicy::AllowStale),
            Url::from_directory_path(r"C:\old").ok()
        );
        let next = info("new.exe", 1);
        assert!(pane.publish_title_refresh(&request, Some(next)));
        assert_eq!(pane.get_title(), "new.exe");
    }

    #[test]
    fn coalesce_retry_and_discard_obsolete_refreshes() {
        let context = PaneTitleContext::default();
        let mut cached = info("old", 1);
        cached.queue_refresh(5, &context);
        cached.queue_refresh(5, &context);
        assert_eq!(context.pending.borrow().len(), 1);
        context.pending.borrow_mut().clear();
        cached.queue_refresh(5, &context);
        let req = context.pending.borrow_mut().pop().unwrap();
        assert!(!cached.accept_refresh(&req, Some(info("reused", 2))));
        assert_eq!(cached.foreground.name, "old");
        assert!(cached.accept_refresh(&req, Some(info("new", 1))));
        assert!(!cached.accept_refresh(&req, Some(info("late", 1))));
        assert_eq!(cached.foreground.name, "new");
        cached.queue_refresh(5, &context);
        let req = context.pending.borrow_mut().pop().unwrap();
        assert!(!cached.accept_refresh(&req, Some(info("new", 1))));
        cached.queue_refresh(5, &context);
        let req = context.pending.borrow_mut().pop().unwrap();
        let sync = info("sync", 1);
        cached.note_sync_refresh(&sync);
        cached = sync;
        assert!(cached.accept_refresh(&req, Some(info("async", 1))));
        assert!(!cached.accept_refresh(&req, None));
        assert_eq!(cached.foreground.name, "sync");
    }

    #[test]
    fn changed_path_or_cwd_with_the_same_process_name_invalidates_titles() {
        for change_path in [true, false] {
            let mut cached = info("same.exe", 1);
            let context = PaneTitleContext::default();
            cached.queue_refresh(5, &context);
            let request = context.pending.borrow_mut().pop().unwrap();
            let mut next = info("same.exe", 1);
            if change_path {
                next.foreground.executable = r"C:\new\same.exe".into();
            } else {
                next.foreground.cwd = r"C:\new".into();
            }
            assert!(cached.accept_refresh(&request, Some(next)));
        }
    }

    #[test]
    fn formatter_changes_are_reported_even_when_the_worker_misses_the_process() {
        let context = PaneTitleContext::default();
        for change in ["none", "cwd", "path", "reused"] {
            let mut cached = info("same.exe", 1);
            cached.queue_refresh(5, &context);
            let req = context.pending.borrow_mut().pop().unwrap();
            let mut next = info("same.exe", 1);
            match change {
                "cwd" => next.foreground.cwd = r"C:\new".into(),
                "path" => next.foreground.executable = r"C:\new\same.exe".into(),
                "reused" => {
                    next.root.start_time = 2;
                    next.foreground.name = "unrelated.exe".into();
                }
                _ => {}
            }
            cached.note_sync_refresh(&next);
            cached = next;
            assert_eq!(
                cached.accept_refresh(&req, None),
                matches!(change, "cwd" | "path")
            );
        }
    }

    #[derive(Debug)]
    struct TestTermConfig;
    impl TerminalConfiguration for TestTermConfig {
        fn color_palette(&self) -> ColorPalette {
            ColorPalette::default()
        }
    }

    #[derive(Debug)]
    struct FakeKiller;
    impl ChildKiller for FakeKiller {
        fn kill(&mut self) -> IoResult<()> {
            Ok(())
        }
        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(FakeKiller)
        }
    }

    struct FakePty;
    impl MasterPty for FakePty {
        fn resize(&self, _: PtySize) -> Result<(), Error> {
            Ok(())
        }
        fn get_size(&self) -> Result<PtySize, Error> {
            Ok(PtySize::default())
        }
        fn try_clone_reader(&self) -> Result<Box<dyn std::io::Read + Send>, Error> {
            Ok(Box::new(std::io::empty()))
        }
        fn take_writer(&self) -> Result<Box<dyn Write + Send>, Error> {
            Ok(Box::new(std::io::sink()))
        }
    }

    // Use a live PID for process lookups without spawning a child waiter
    // or depending on a global Mux to handle child termination.
    fn test_pane() -> LocalPane {
        LocalPane {
            pane_id: 5,
            terminal: Mutex::new(Terminal::new(
                TerminalSize::default(),
                Arc::new(TestTermConfig),
                "WezTerm",
                "test",
                Box::new(std::io::sink()),
            )),
            process: Mutex::new(ProcessState::Running {
                child_waiter: bounded(1).1,
                pid: Some(std::process::id()),
                signaller: Box::new(FakeKiller),
                killed: false,
            }),
            pty: Mutex::new(Box::new(FakePty)),
            writer: Mutex::new(Box::new(std::io::sink())),
            domain_id: 0,
            tmux_domain: Mutex::new(None),
            proc_list: Mutex::new(None),
            command_description: String::new(),
        }
    }

    /// Collecting everything under one lock must match the individual getters,
    /// and an explicit title must not cause any process lookup.
    #[test]
    fn title_info_matches_the_individual_getters() {
        let pane = test_pane();
        pane.perform_actions(vec![
            Action::OperatingSystemCommand(Box::new(
                termwiz::escape::OperatingSystemCommand::SetWindowTitle("custom".into()),
            )),
            Action::OperatingSystemCommand(Box::new(
                termwiz::escape::OperatingSystemCommand::ITermProprietary(
                    termwiz::escape::osc::ITermProprietary::SetUserVar {
                        name: "key".into(),
                        value: "value".into(),
                    },
                ),
            )),
        ]);

        let context = PaneTitleContext::default();
        let info = pane.get_title_info(&context);
        assert_eq!(info.title, "custom");
        assert_eq!(info.title, pane.get_title());
        assert_eq!(info.user_vars.get("key").map(|s| s.as_str()), Some("value"));
        assert_eq!(info.user_vars, pane.copy_user_vars());
        assert_eq!(info.has_unseen_output, pane.has_unseen_output());
        assert_eq!(info.progress, pane.get_progress());
        assert!(context.pending.borrow().is_empty());
        assert!(pane.proc_list.lock().is_none());
    }

    fn pane_with_expired_name() -> LocalPane {
        let pane = test_pane();
        // The Windows process API skips the test runner's own start time.
        // Give the cached process a known start time to permit deferred refresh.
        let mut expired = info("expired", 1);
        expired.updated = Instant::now() - PROC_LIST_CACHE_TTL * 2;
        pane.proc_list.lock().replace(expired);
        pane
    }

    #[test]
    fn background_refresh_cannot_overwrite_an_immediate_lookup() {
        let pane = pane_with_expired_name();
        let context = PaneTitleContext::default();
        pane.get_title_info(&context);
        let request = context.pending.borrow_mut().pop().unwrap();

        let fresh = pane
            .divine_process_list(CachePolicy::FetchImmediate)
            .unwrap();
        // Match the current PID and start time so only the old ticket is invalid.
        let mut late = CachedProcInfo::new(fresh.root.clone());
        let name = fresh.foreground.name.clone();
        drop(fresh);
        late.foreground.name = "late".into();
        assert!(!pane.publish_title_refresh(&request, Some(late)));
        assert_eq!(
            pane.proc_list.lock().as_ref().unwrap().foreground.name,
            name
        );
    }

    #[test]
    fn foreground_and_title_lookups_share_one_pending_refresh() {
        let _lock = crate::test::TEST_LOCK.lock();
        let _executor = promise::spawn::SimpleExecutor::new();
        let pane = pane_with_expired_name();
        let foreground = pane
            .get_foreground_process_info(CachePolicy::AllowStale)
            .unwrap();
        assert_eq!(foreground.name, "expired");

        // The standalone request is queued but the executor hasn't run it yet.
        let context = PaneTitleContext::default();
        assert_eq!(pane.get_title_info(&context).title, "expired");
        assert!(context.pending.borrow().is_empty());
    }

    #[test]
    fn only_title_info_returns_expired_names() {
        let pane = pane_with_expired_name();
        let context = PaneTitleContext::default();
        assert_eq!(pane.get_title_info(&context).title, "expired");
        assert_eq!(context.pending.take().len(), 1);

        let title = pane.get_title();
        assert_ne!(title, "expired");
        assert_ne!(title, "wezterm");
        assert_eq!(pane.get_title_info(&context).title, title);
        assert!(context.pending.borrow().is_empty());
    }
}
