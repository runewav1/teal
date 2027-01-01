//! Launch additional terminal sessions without blocking the window event loop.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use winit::event_loop::EventLoopProxy;

use crate::config::Config;
use crate::config::profiles::{self, Profile};
use crate::datastruct::split_tree::Direction;
use crate::input::binding::Action;
use crate::session::{Session, SessionEvent};
use crate::terminal::pwd;
use crate::workspace::{PaneId, TabId};

const MAX_PENDING_LAUNCHES: usize = 32;

#[derive(Clone, Copy)]
pub(crate) enum Placement {
    Tab { after_current: bool },
    Split(Direction),
    Float,
}

pub(crate) struct Launch {
    pub(crate) tab: TabId,
    pub(crate) source: PaneId,
    pub(crate) placement: Placement,
    pub(crate) grid: (u16, u16, u32, u32),
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) config: Arc<Config>,
    pub(crate) action: Option<crate::user_actions::Launch>,
    pub(crate) profile: Option<ProfileLaunch>,
}

pub(crate) enum ProfileLaunch {
    Named(String),
    Inherited(Profile),
    Remote { host: String, cwd: Option<String> },
}

impl ProfileLaunch {
    fn spawn(
        self,
        grid: crate::attachment::state::Grid,
        proxy: EventLoopProxy<SessionEvent>,
        config: &Config,
        cwd: Option<&std::path::Path>,
    ) -> Result<Session> {
        let profile = match self {
            Self::Named(id) => profiles::load_one(&id)?,
            Self::Inherited(profile) => profile,
            Self::Remote { host, cwd } => {
                // A sibling must not take over the parent's selected PTY.
                return Session::attach_remote(
                    &crate::remote::Target::restore(host),
                    crate::attachment::Selection::New,
                    proxy,
                    config,
                    None,
                    grid,
                    cwd,
                );
            }
        };
        Session::spawn_profile(grid, proxy, config, profile, cwd)
    }
}

pub(super) struct Completion {
    pub(super) tab: TabId,
    pub(super) source: PaneId,
    pub(super) placement: Placement,
    pub(super) config_generation: u64,
    pub(super) remaining: Vec<Action>,
    pub(super) session: Result<Box<Session>>,
}

enum Job {
    Launch(Box<Launch>, u64, Vec<Action>),
    Discard(Box<Session>),
}

#[derive(Default)]
pub(super) struct PaneSpawner {
    worker: Option<Worker>,
    pending: usize,
}

struct Worker {
    requests: Sender<Job>,
    completions: Receiver<Completion>,
    stopping: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl PaneSpawner {
    pub(super) fn launch(
        &mut self,
        proxy: &EventLoopProxy<SessionEvent>,
        launch: Launch,
        config_generation: u64,
        remaining: Vec<Action>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.pending < MAX_PENDING_LAUNCHES,
            "too many pending pane launches"
        );
        let worker = match &self.worker {
            Some(worker) => worker,
            None => self.worker.insert(Worker::start(proxy.clone())?),
        };
        worker
            .requests
            .send(Job::Launch(Box::new(launch), config_generation, remaining))
            .map_err(|_| anyhow::anyhow!("the pane launcher has stopped"))?;
        self.pending += 1;
        Ok(())
    }

    pub(super) fn take_completion(&mut self) -> Option<Completion> {
        let completion = self.worker.as_ref()?.completions.try_recv().ok()?;
        self.pending -= 1;
        Some(completion)
    }

    pub(super) fn discard(&self, session: Box<Session>) {
        if let Some(worker) = &self.worker {
            // Dropping a session terminates the child and joins its IO thread.
            let _ = worker.requests.send(Job::Discard(session));
        }
    }
}

impl Drop for PaneSpawner {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stopping.store(true, Ordering::Release);
            drop(worker.requests);
            drop(worker.completions);
            // Finish a launch already inside the OS and clean up its child,
            // but don't launch any queued commands while the window exits.
            let _ = worker.thread.join();
        }
    }
}

impl Worker {
    fn start(proxy: EventLoopProxy<SessionEvent>) -> Result<Self> {
        let (requests, jobs) = mpsc::channel();
        let (done, completions) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let thread = thread::Builder::new()
            .name("teal-pane-launcher".into())
            .spawn(move || {
                while let Ok(job) = jobs.recv() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    match job {
                        Job::Launch(launch, config_generation, remaining) => {
                            let (cols, rows, width, height) = launch.grid;
                            let cwd = launch.cwd.filter(|cwd| pwd::is_spawnable_cwd(cwd));
                            let session = match (launch.profile, launch.action) {
                                (Some(profile), _) => profile.spawn(
                                    launch.grid,
                                    proxy.clone(),
                                    &launch.config,
                                    cwd.as_deref(),
                                ),
                                (None, Some(action)) => Session::spawn_action(
                                    launch.grid,
                                    proxy.clone(),
                                    &launch.config,
                                    action,
                                    launch.source,
                                    cwd.as_deref(),
                                ),
                                (None, None) => Session::spawn_with_config_cwd(
                                    cols,
                                    rows,
                                    width,
                                    height,
                                    proxy.clone(),
                                    &launch.config,
                                    cwd.as_deref(),
                                ),
                            }
                            .map(Box::new);
                            if stop.load(Ordering::Acquire)
                                || done
                                    .send(Completion {
                                        tab: launch.tab,
                                        source: launch.source,
                                        placement: launch.placement,
                                        config_generation,
                                        remaining,
                                        session,
                                    })
                                    .is_err()
                                || proxy.send_event(SessionEvent::Spawned).is_err()
                            {
                                break;
                            }
                        }
                        Job::Discard(session) => drop(session),
                    }
                }
            })
            .context("failed to start the pane launcher")?;
        Ok(Self {
            requests,
            completions,
            stopping,
            thread,
        })
    }
}
