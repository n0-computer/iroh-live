//! A Tokio runtime entered on the threads Bevy runs systems on.

use bevy::{
    app::{TaskPoolOptions, TaskPoolPlugin},
    platform::sync::Arc,
    prelude::*,
};
use tokio::runtime::Handle;
use tracing::debug;

/// Enters a Tokio runtime on the threads that run Bevy's systems.
///
/// A system can then call what spawns onto the runtime, such as starting a
/// player or a network task, without entering it first. Bevy runs systems
/// on its task pool threads and on the main thread. The pool threads enter
/// the runtime as they start, which needs Bevy's [`TaskPoolPlugin`] from
/// [`task_pools`](Self::task_pools). The main thread enters it when this
/// plugin is added, unless it is inside a runtime's context already.
///
/// The threads stay entered for as long as they run, so this suits a
/// runtime that outlives the app, such as one `main` creates and drops
/// after [`App::run`] returns.
///
/// # Examples
///
/// ```no_run
/// use bevy::prelude::*;
/// use moq_ext_bevy::TokioPlugin;
///
/// let runtime = tokio::runtime::Runtime::new().expect("a runtime");
/// let tokio = TokioPlugin::new(runtime.handle().clone());
/// App::new()
///     .add_plugins((DefaultPlugins.set(tokio.task_pools()), tokio))
///     .run();
/// ```
#[derive(Debug, Clone)]
pub struct TokioPlugin {
    handle: Handle,
}

impl TokioPlugin {
    /// Creates the plugin for the runtime `handle` points to.
    pub fn new(handle: Handle) -> Self {
        Self { handle }
    }

    /// Returns Bevy's task pool plugin, with every pool thread entering the runtime as it starts.
    ///
    /// Set it on [`DefaultPlugins`] in place of the default one. The pools
    /// are otherwise as Bevy sizes them by default.
    pub fn task_pools(&self) -> TaskPoolPlugin {
        let mut options = TaskPoolOptions::default();
        for pool in [
            &mut options.io,
            &mut options.async_compute,
            &mut options.compute,
        ] {
            let handle = self.handle.clone();
            pool.on_thread_spawn = Some(Arc::new(move || enter_until_thread_ends(&handle)));
        }
        TaskPoolPlugin {
            task_pool_options: options,
        }
    }
}

impl Plugin for TokioPlugin {
    fn build(&self, _app: &mut App) {
        // A guard of the caller's own would have to drop after this one,
        // which Tokio refuses, so an entered thread stays as it is.
        if Handle::try_current().is_ok() {
            debug!("the main thread is inside a Tokio runtime already");
        } else {
            enter_until_thread_ends(&self.handle);
        }
    }
}

/// Enters the runtime on this thread until the thread ends.
///
/// Tokio's guard ends the context when dropped, so it is leaked. Guards must
/// drop in the reverse order of their creation, and this one never drops, so
/// none created before it may drop while the thread runs.
fn enter_until_thread_ends(handle: &Handle) {
    std::mem::forget(handle.enter());
}
