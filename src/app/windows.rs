use std::path::PathBuf;

use super::*;

/// The last entry is the most recently focused window. A detached workspace
/// remains the sole entry until its native window is recreated.
pub(super) struct Windows {
    pub(super) items: Vec<App>,
    resident: bool,
    config_watch: Option<ConfigWatch>,
    pub(super) config_reload_at: Option<Instant>,
    pub(super) startup_error: Option<anyhow::Error>,
}

impl Windows {
    pub(super) fn new(first: App, resident: bool) -> Self {
        let config = &first.config;
        let config_proxy = first.proxy.clone();
        let config_watch = ConfigWatch::new(move || {
            let _ = config_proxy.send_event(SessionEvent::ConfigChanged);
        })
        .inspect_err(|error| warn!("cannot start the config watcher: {error}"))
        .ok()
        .map(|mut watcher| {
            watcher.update(config.source_paths());
            watcher
        });
        if config_watch.is_some() {
            debug!(
                Config,
                "watching {} configuration sources",
                config.source_paths().count()
            );
        }
        let config_reload_at = (config_watch.is_some() && config.sources_changed())
            .then(|| Instant::now() + CONFIG_SAVE_QUIET);
        Self {
            items: vec![first],
            resident,
            config_watch,
            config_reload_at,
            startup_error: None,
        }
    }

    pub(super) fn current(&mut self) -> &mut App {
        self.items.last_mut().unwrap()
    }

    pub(super) fn for_token(&mut self, token: u64) -> &mut App {
        let index = self
            .items
            .iter_mut()
            .rposition(|app| {
                app.workspace.as_mut().is_some_and(|ws| {
                    ws.sessions_mut()
                        .any(|(_, s)| s.invoking_pane(token).is_some())
                })
            })
            .unwrap_or(self.items.len() - 1);
        &mut self.items[index]
    }

    pub(super) fn reload_config(&mut self) {
        self.config_reload_at = None;
        debug!(Config, "reloading configuration");
        let next = self.current().config.reloaded();
        if let Some(watcher) = &mut self.config_watch {
            // Keep watching newly referenced files even if this save is rejected.
            watcher.update(next.source_paths());
            if next.sources_changed() {
                self.config_reload_at = Some(Instant::now() + CONFIG_SAVE_QUIET);
                return;
            }
        }
        if !next.diagnostics().is_empty() {
            for diagnostic in next.diagnostics() {
                warn!("config reload rejected: {diagnostic}");
            }
            return;
        }

        let next = Arc::new(next);
        for app in &mut self.items {
            app.apply_config(next.clone());
        }
    }

    fn inherited_cwd(&mut self, token: u64) -> Option<PathBuf> {
        if !self.current().config.window.inherit_working_directory {
            return None;
        }
        if token != 0
            && let Some(session) = self
                .items
                .iter_mut()
                .filter_map(|app| app.workspace.as_mut())
                .flat_map(Workspace::sessions_mut)
                .find_map(|(_, session)| session.invoking_pane(token))
        {
            return action::local_cwd(session);
        }
        action::local_cwd(self.current().workspace.as_ref()?.focused())
    }

    pub(super) fn new_window(&mut self, event_loop: &ActiveEventLoop, token: u64) -> Result<()> {
        let cwd = self.inherited_cwd(token);
        self.open(event_loop, cwd)
    }

    fn open(&mut self, event_loop: &ActiveEventLoop, cwd: Option<PathBuf>) -> Result<()> {
        let current = self.current();
        if current.window.is_none() {
            current.open_window(event_loop, None)?;
        } else {
            let mut app = App::new(current.proxy.clone(), current.config.clone(), None);
            let cwd = cwd.filter(|path| crate::terminal::pwd::is_spawnable_cwd(path));
            app.open_window(event_loop, cwd.as_deref())?;
            self.items.push(app);
        }
        if let Some(window) = &self.current().window {
            window.focus_window();
        }
        Ok(())
    }

    pub(super) fn finish_requests(&mut self, event_loop: &ActiveEventLoop) {
        for index in (0..self.items.len()).rev() {
            let app = &mut self.items[index];
            if std::mem::take(&mut app.reload_requested) {
                self.config_reload_at = Some(Instant::now());
            }
            let Some(request) = app.window_request.take() else {
                continue;
            };
            match request {
                WindowRequest::Open(cwd) => {
                    if let Err(error) = self.open(event_loop, cwd) {
                        warn!("could not open a new window: {error:#}");
                    }
                }
                WindowRequest::Close | WindowRequest::Empty if self.items.len() > 1 => {
                    self.items.remove(index);
                }
                WindowRequest::Close | WindowRequest::CloseAll => {
                    if self.resident && !self.current().config.app.quit_after_last_window_closed {
                        self.items.drain(..self.items.len() - 1);
                        self.current().detach_window();
                    } else {
                        event_loop.exit();
                    }
                    return;
                }
                WindowRequest::Empty => {
                    event_loop.exit();
                    return;
                }
            }
        }
    }

    pub(super) fn dispatch(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: WindowEvent,
    ) {
        let Some(index) = self
            .items
            .iter()
            .rposition(|app| app.window.as_ref().is_some_and(|window| window.id() == id))
        else {
            return;
        };
        let app = &mut self.items[index];
        let focused = matches!(event, WindowEvent::Focused(true));
        app.window_event(event);
        let pending = app.window_request.is_some() || app.reload_requested;
        if focused {
            self.items[index..].rotate_left(1);
        }
        if pending {
            self.finish_requests(event_loop);
        }
    }
}
