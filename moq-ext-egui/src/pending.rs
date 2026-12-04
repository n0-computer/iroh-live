//! A task whose one result a window collects on a later frame.

use std::task::Poll;

use moq_ext_sources::pending::Pending as Task;

/// A task whose one result a window collects on a later frame.
///
/// An egui window cannot await. It starts work such as a dial or a device
/// open with [`spawn`](Self::spawn), and asks [`poll`](Self::poll) on each
/// frame until the result is there. The task repaints the window when it
/// finishes, so the window draws the result at once. Dropping the handle
/// aborts the task. It wraps [`moq_ext_sources::pending::Pending`] and
/// adds the repaint.
///
/// # Examples
///
/// ```no_run
/// use std::task::Poll;
///
/// use moq_ext_egui::Pending;
///
/// # fn update(ctx: &egui::Context, pending: &mut Option<Pending<u32>>) {
/// let task = pending.get_or_insert_with(|| Pending::spawn(ctx, async { 42 }));
/// if let Poll::Ready(result) = task.poll() {
///     println!("finished with {result:?}");
///     *pending = None;
/// }
/// # }
/// ```
#[derive(Debug)]
pub struct Pending<T>(Task<T>);

impl<T: Send + 'static> Pending<T> {
    /// Runs `future` in a task and repaints `ctx` when it finishes.
    ///
    /// A result that arrives after [`cancel`](Self::cancel) or a drop is
    /// dropped.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn spawn(ctx: &egui::Context, future: impl Future<Output = T> + Send + 'static) -> Self {
        Self::spawn_with_late(ctx, future, drop)
    }

    /// Runs `future` in a task, and hands a result nobody waits for any more to `late`.
    ///
    /// For a result that holds something to close, such as a session that
    /// connected after the window gave up on it. The task can only finish
    /// late after [`cancel`](Self::cancel), since a drop aborts it.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn spawn_with_late(
        ctx: &egui::Context,
        future: impl Future<Output = T> + Send + 'static,
        late: impl FnOnce(T) + Send + 'static,
    ) -> Self {
        let ctx = ctx.clone();
        Self(Task::spawn_with(future, late, move || {
            ctx.request_repaint()
        }))
    }

    /// Returns the result once the task has finished.
    ///
    /// Returns `Ready(None)` for a task that stopped without a result, which
    /// happens after [`cancel`](Self::cancel), and while the runtime shuts
    /// down.
    pub fn poll(&mut self) -> Poll<Option<T>> {
        self.0.poll()
    }

    /// Stops the task and returns a result it delivered before it stopped.
    pub fn cancel(&mut self) -> Option<T> {
        self.0.cancel()
    }

    /// Waits for the result, keeping the task alive until it is there.
    ///
    /// See [`moq_ext_sources::pending::Pending::wait`] for when to use it.
    /// Cancel safe: dropping the future aborts the task, as dropping the
    /// handle does.
    pub async fn wait(self) -> Option<T> {
        self.0.wait().await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// The wrapper hands the result over as the shared task does, which tests the rest.
    #[tokio::test]
    async fn a_finished_task_hands_over_its_result() {
        let ctx = egui::Context::default();
        let mut pending = Pending::spawn(&ctx, async { 7 });
        let result = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Poll::Ready(result) = pending.poll() {
                    return result;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the task finished");
        assert_eq!(result, Some(7));
    }
}
