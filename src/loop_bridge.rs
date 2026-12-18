//! Cross-thread bridge onto the single-threaded `uWebSockets` Event Loop.
//!
//! This module provides three cohesive primitives:
//!
//! - [`LoopExecutor`] — the seam abstracting how closures are scheduled onto the
//!   Event Loop, implemented by [`UwsLoopAdapter`] in production (guarded by an
//!   [`RwLock`] liveness gate) and `TestLoopExecutor` in tests.
//! - `EventLoopBridge` — a cheaply cloneable handle that schedules fire-and-forget
//!   closures (`EventLoopBridge::defer`) or awaits typed results
//!   (`EventLoopBridge::call`) via `tokio::sync::oneshot` with zero lost-wakeup
//!   races and zero `tokio::spawn` overhead.
//! - `LoopSlab`, `LoopToken`, and `LoopHandleStore` — a loop-thread
//!   generational slab that stores `!Send + !Sync` native handles on the owning
//!   Event Loop thread and exposes `Copy + Send + Sync` tokens to async Tokio
//!   tasks without a single line of `unsafe`.

use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::oneshot;
use uwebsockets_rs::app::NativeApp;
use uwebsockets_rs::listen_socket::ListenSocket;
use uwebsockets_rs::uws_loop::UwsLoop;

/// Admission policy for awaited loop calls. Cleanup always bypasses the limit.
#[derive(Clone, Copy, Debug, Default)]
pub enum DispatchPolicy {
    #[default]
    Wait,
    Reject,
    Timeout(std::time::Duration),
}

/// Errors returned when dispatching work to the Event Loop via `EventLoopBridge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopError {
    Saturated,
    TimedOut,
    /// The Event Loop has been closed or shut down before the closure could run.
    Closed,
    /// The deferred closure panicked while executing on the Event Loop.
    Panicked,
}

impl fmt::Display for LoopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoopError::Closed => write!(f, "event loop is closed"),
            LoopError::Saturated => write!(f, "event loop queue full"),
            LoopError::TimedOut => write!(f, "event loop admission timed out"),
            LoopError::Panicked => write!(f, "deferred closure panicked on the event loop"),
        }
    }
}

impl std::error::Error for LoopError {}

/// Seam abstracting how closures are scheduled onto the Event Loop.
pub trait LoopExecutor: Send + Sync + 'static {
    /// Schedules `f` to execute on the Event Loop.
    ///
    /// Returns `Err(LoopError::Closed)` if the Event Loop has already been marked closed.
    fn defer(&self, f: Box<dyn FnOnce() + Send + 'static>) -> Result<(), LoopError>;

    /// Marks the Event Loop as closed so subsequent dispatches fail with
    /// [`LoopError::Closed`].
    fn mark_closed(&self);

    /// Returns `true` if the Event Loop has been marked closed.
    fn is_closed(&self) -> bool;
}

/// Production [`LoopExecutor`] backed by a native [`UwsLoop`] and an [`RwLock`]
/// liveness gate.
///
/// Cross-thread [`defer`](LoopExecutor::defer) calls hold a shared read lock
/// across `UwsLoop::defer`, while [`mark_closed`](LoopExecutor::mark_closed)
/// acquires the exclusive write lock. This guarantees that Event Loop teardown
/// can never race with an in-flight `uws_loop_defer` call.
pub struct UwsLoopAdapter {
    uws_loop: UwsLoop,
    closed: RwLock<bool>,
}

impl UwsLoopAdapter {
    pub(crate) fn new(uws_loop: UwsLoop) -> Self {
        Self {
            uws_loop,
            closed: RwLock::new(false),
        }
    }
}

impl LoopExecutor for UwsLoopAdapter {
    fn defer(&self, f: Box<dyn FnOnce() + Send + 'static>) -> Result<(), LoopError> {
        let closed = self.closed.read().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(LoopError::Closed);
        }
        let uws_loop = self.uws_loop.clone();
        // Hold the read lock across `uws_loop.defer` so `mark_closed()` (write lock)
        // waits for any in-flight native defer call before teardown proceeds.
        self.uws_loop
            .defer(move || {
                debug_assert!(
                    uws_loop.is_on_loop_thread(),
                    "deferred callback executed off the owning Event Loop thread"
                );
                f();
            })
            .map_err(|_| LoopError::Closed)
    }

    fn mark_closed(&self) {
        let mut closed = self.closed.write().unwrap_or_else(|e| e.into_inner());
        *closed = true;
    }

    fn is_closed(&self) -> bool {
        *self.closed.read().unwrap_or_else(|e| e.into_inner())
    }
}

/// Execution mode for `TestLoopExecutor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestExecutorMode {
    /// Runs each deferred closure synchronously inside [`LoopExecutor::defer`].
    Eager,
    /// Enqueues deferred closures until explicitly driven via
    /// [`TestLoopExecutor::run_next`] or [`TestLoopExecutor::run_all`].
    Queued,
}

/// Deterministic, in-process [`LoopExecutor`] for unit and integration tests
/// without native C++ sockets.
#[allow(dead_code)]
pub(crate) struct TestLoopExecutor {
    mode: TestExecutorMode,
    closed: RwLock<bool>,
    queue: Mutex<VecDeque<Box<dyn FnOnce() + Send + 'static>>>,
}

#[allow(dead_code)]
impl TestLoopExecutor {
    /// Creates an executor that runs deferred closures synchronously inside
    /// `defer()` (simulating completion before a caller's first `.await` poll).
    pub(crate) fn eager() -> Self {
        Self {
            mode: TestExecutorMode::Eager,
            closed: RwLock::new(false),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    /// Creates an executor that queues deferred closures until driven manually
    /// (simulating completion after a caller's first `.await` poll).
    pub(crate) fn queued() -> Self {
        Self {
            mode: TestExecutorMode::Queued,
            closed: RwLock::new(false),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    /// Runs the next queued closure, catching any panic so the test thread is
    /// not aborted. Returns `true` if a closure was executed.
    pub(crate) fn run_next(&self) -> bool {
        let next = {
            let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.pop_front()
        };

        if let Some(f) = next {
            run_with_panic_containment(f);
            true
        } else {
            false
        }
    }

    /// Drains and executes all currently queued closures (including any newly
    /// deferred while running). Returns the number of closures executed.
    pub(crate) fn run_all(&self) -> usize {
        let mut executed = 0;
        while self.run_next() {
            executed += 1;
        }
        executed
    }

    /// Returns the number of closures currently waiting in the queue.
    pub(crate) fn pending_count(&self) -> usize {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Drops all queued closures without executing them (simulating an Event
    /// Loop shutting down with unexecuted callbacks). Returns the number dropped.
    pub(crate) fn drop_pending(&self) -> usize {
        let drained: Vec<_> = {
            let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.drain(..).collect()
        };
        drained.len()
    }
}

impl LoopExecutor for TestLoopExecutor {
    fn defer(&self, f: Box<dyn FnOnce() + Send + 'static>) -> Result<(), LoopError> {
        {
            let closed = self.closed.read().unwrap_or_else(|e| e.into_inner());
            if *closed {
                return Err(LoopError::Closed);
            }
            if self.mode == TestExecutorMode::Queued {
                let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                queue.push_back(f);
                return Ok(());
            }
        }

        // Eager mode: release the read lock before executing `f` so re-entrant
        // calls to `mark_closed()` inside `f` do not deadlock.
        run_with_panic_containment(f);
        Ok(())
    }

    fn mark_closed(&self) {
        let mut closed = self.closed.write().unwrap_or_else(|e| e.into_inner());
        *closed = true;
    }

    fn is_closed(&self) -> bool {
        *self.closed.read().unwrap_or_else(|e| e.into_inner())
    }
}

/// Bridge for scheduling work from arbitrary Tokio threads onto the owning
/// Event Loop and awaiting typed results.
pub(crate) struct EventLoopBridge<E: LoopExecutor = UwsLoopAdapter> {
    pub(crate) policy: DispatchPolicy,
    pending: Arc<tokio::sync::Semaphore>,
    executor: Arc<E>,
}

impl<E: LoopExecutor> Clone for EventLoopBridge<E> {
    fn clone(&self) -> Self {
        Self {
            executor: Arc::clone(&self.executor),
            policy: self.policy,
            pending: self.pending.clone(),
        }
    }
}

impl<E: LoopExecutor> fmt::Debug for EventLoopBridge<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventLoopBridge")
            .field("is_closed", &self.executor.is_closed())
            .finish()
    }
}

impl EventLoopBridge<UwsLoopAdapter> {
    /// Creates a production bridge wrapping a native [`UwsLoop`].
    pub(crate) fn from_uws_loop(uws_loop: UwsLoop) -> Self {
        Self::new(UwsLoopAdapter::new(uws_loop))
    }
}

impl<E: LoopExecutor> EventLoopBridge<E> {
    /// Creates a bridge backed by the given [`LoopExecutor`].
    pub(crate) fn new(executor: E) -> Self {
        Self {
            executor: Arc::new(executor),
            policy: DispatchPolicy::Wait,
            pending: Arc::new(tokio::sync::Semaphore::new(4096)),
        }
    }

    /// Creates a bridge sharing an existing `Arc<E>`.
    #[cfg(test)]
    pub(crate) fn from_arc(executor: Arc<E>) -> Self {
        Self {
            executor,
            policy: DispatchPolicy::Wait,
            pending: Arc::new(tokio::sync::Semaphore::new(4096)),
        }
    }

    /// Configure before installing routes. Cleanup via defer bypasses this queue.
    pub(crate) fn set_limit(&mut self, limit: usize) {
        self.pending = Arc::new(tokio::sync::Semaphore::new(limit));
    }

    /// Schedules a fire-and-forget closure on the Event Loop without spawning a
    /// Tokio task.
    pub(crate) fn defer(&self, f: impl FnOnce() + Send + 'static) -> Result<(), LoopError> {
        self.executor.defer(Box::new(f))
    }

    /// Schedules closing the native application identified by `app_token` on
    /// the Event Loop thread, removing it from `LoopHandleStore` first.
    pub(crate) fn close_app(&self, app_token: LoopToken<NativeApp>) -> Result<(), LoopError> {
        self.defer(move || {
            if let Some(app) = LoopHandleStore::remove(app_token) {
                let _ = app.close();
            }
        })
    }

    /// Schedules closing the listen socket identified by `socket_token` on the
    /// Event Loop thread, removing it from `LoopHandleStore` first.
    #[allow(dead_code)]
    pub(crate) fn close_listen_socket(
        &self,
        socket_token: LoopToken<ListenSocket>,
    ) -> Result<(), LoopError> {
        self.defer(move || {
            if let Some(socket) = LoopHandleStore::remove(socket_token) {
                socket.close();
            }
        })
    }

    /// Schedules `f` on the Event Loop and awaits its return value via a
    /// `tokio::sync::oneshot` channel.
    ///
    /// - Resolves immediately if `f` completes before the first `.await` poll.
    /// - Returns `Err(LoopError::Closed)` if the Event Loop is already closed
    ///   or shuts down before executing `f`.
    /// - Returns `Err(LoopError::Panicked)` if `f` panics on the Event Loop.
    pub(crate) async fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, LoopError> {
        self.dispatch_call(f, false, self.policy).await
    }

    pub(crate) async fn cancellable<R: Send + 'static>(
        &self,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, LoopError> {
        self.dispatch_call(f, true, self.policy).await
    }

    pub(crate) async fn try_call<R: Send + 'static>(
        &self,
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, LoopError> {
        self.dispatch_call(f, true, DispatchPolicy::Reject).await
    }

    async fn dispatch_call<R: Send + 'static>(
        &self,
        f: impl FnOnce() -> R + Send + 'static,
        optional: bool,
        policy: DispatchPolicy,
    ) -> Result<R, LoopError> {
        let permits = self.pending.clone();
        let permit = match policy {
            DispatchPolicy::Wait => permits
                .acquire_owned()
                .await
                .map_err(|_| LoopError::Closed)?,
            DispatchPolicy::Reject => permits.try_acquire_owned().map_err(|e| match e {
                tokio::sync::TryAcquireError::Closed => LoopError::Closed,
                tokio::sync::TryAcquireError::NoPermits => LoopError::Saturated,
            })?,
            DispatchPolicy::Timeout(limit) => tokio::time::timeout(limit, permits.acquire_owned())
                .await
                .map_err(|_| LoopError::TimedOut)?
                .map_err(|_| LoopError::Closed)?,
        };
        let (tx, rx) = oneshot::channel::<Result<R, LoopError>>();

        self.executor.defer(Box::new(move || {
            let _permit = permit;
            if optional && tx.is_closed() {
                return;
            }
            let outcome = catch_unwind(AssertUnwindSafe(f)).map_err(|payload| {
                log_caught_panic(&payload);
                LoopError::Panicked
            });
            // If the caller dropped the `call()` future, discard the result cleanly.
            let _ = tx.send(outcome);
        }))?;

        match rx.await {
            Ok(outcome) => outcome,
            // Sender dropped without sending: Event Loop shut down before running `f`.
            Err(_) => Err(LoopError::Closed),
        }
    }

    /// Marks the Event Loop as closed, preventing further dispatches.
    pub(crate) fn mark_closed(&self) {
        self.pending.close();
        self.executor.mark_closed();
    }

    /// Returns `true` if the Event Loop has been marked closed.
    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.executor.is_closed()
    }
}

fn run_with_panic_containment(f: Box<dyn FnOnce() + Send + 'static>) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
        log_caught_panic(&payload);
    }
}

fn log_caught_panic(_: &Box<dyn Any + Send>) {
    tracing::error!("async_uws: panic in EventLoopBridge deferred closure");
}

// ---------------------------------------------------------------------------
// Loop-thread generational slab & LoopToken<T>
// ---------------------------------------------------------------------------

/// Thread-safe generational handle referencing a `!Send` native object stored
/// in a [`LoopSlab<T>`] on the Event Loop thread.
///
/// `LoopToken<T>` is `Copy + Clone + Send + Sync` regardless of whether `T` is
/// `Send` or `Sync`.
pub(crate) struct LoopToken<T> {
    index: usize,
    generation: u64,
    // `fn() -> T` is `Send + Sync` for all `T`, including `!Send + !Sync` handles.
    _marker: PhantomData<fn() -> T>,
}

impl<T> Copy for LoopToken<T> {}

impl<T> Clone for LoopToken<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> PartialEq for LoopToken<T> {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && self.generation == other.generation
    }
}

impl<T> Eq for LoopToken<T> {}

impl<T> Hash for LoopToken<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.index.hash(state);
        self.generation.hash(state);
    }
}

impl<T> fmt::Debug for LoopToken<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoopToken")
            .field("index", &self.index)
            .field("generation", &self.generation)
            .finish()
    }
}

#[allow(dead_code)]
impl<T> LoopToken<T> {
    fn stored(self) -> LoopToken<Rc<RefCell<T>>> {
        LoopToken {
            index: self.index,
            generation: self.generation,
            _marker: PhantomData,
        }
    }
    pub(crate) fn index(&self) -> usize {
        self.index
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

// A fresh identity survives registry resets and prevents tokens from another
// event loop from addressing a same-index slot.
fn next_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

struct Slot<T> {
    generation: u64,
    value: Option<T>,
}

/// Generational slab living on the Event Loop thread (`!Send + !Sync`).
///
/// Vacated slots are tracked in a free-list and have their generation counter
/// incremented on removal so stale `LoopToken`s never alias a reused slot.
pub(crate) struct LoopSlab<T> {
    slots: Vec<Slot<T>>,
    free_list: Vec<usize>,
    len: usize,
    // Keeps `LoopSlab<T>` strictly `!Send + !Sync` without any `unsafe`.
    _not_send_sync: PhantomData<Rc<()>>,
}

impl<T> Default for LoopSlab<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl<T> LoopSlab<T> {
    /// Creates an empty generational slab.
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_list: Vec::new(),
            len: 0,
            _not_send_sync: PhantomData,
        }
    }

    /// Inserts `value` into the slab and returns a generational `LoopToken`.
    pub(crate) fn insert(&mut self, value: T) -> LoopToken<T> {
        let (index, generation) = if let Some(index) = self.free_list.pop() {
            let slot = &mut self.slots[index];
            debug_assert!(slot.value.is_none(), "free-list slot must be vacant");
            slot.value = Some(value);
            (index, slot.generation)
        } else {
            let index = self.slots.len();
            let generation = next_generation();
            self.slots.push(Slot {
                generation,
                value: Some(value),
            });
            (index, generation)
        };

        self.len += 1;
        LoopToken {
            index,
            generation,
            _marker: PhantomData,
        }
    }

    /// Returns a shared reference to the value referenced by `token`, or `None`
    /// if the token is stale or out of bounds.
    pub(crate) fn get(&self, token: LoopToken<T>) -> Option<&T> {
        let slot = self.slots.get(token.index)?;
        if slot.generation == token.generation {
            slot.value.as_ref()
        } else {
            None
        }
    }

    /// Returns a mutable reference to the value referenced by `token`, or `None`
    /// if the token is stale or out of bounds.
    pub(crate) fn get_mut(&mut self, token: LoopToken<T>) -> Option<&mut T> {
        let slot = self.slots.get_mut(token.index)?;
        if slot.generation == token.generation {
            slot.value.as_mut()
        } else {
            None
        }
    }

    /// Removes and returns the value referenced by `token`, bumping the slot's
    /// generation counter so any copies of `token` immediately become invalid.
    pub(crate) fn remove(&mut self, token: LoopToken<T>) -> Option<T> {
        let slot = self.slots.get_mut(token.index)?;
        if slot.generation != token.generation {
            return None;
        }
        let value = slot.value.take()?;
        slot.generation = next_generation();
        self.free_list.push(token.index);
        self.len -= 1;
        Some(value)
    }

    /// Returns the number of live entries in the slab.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the slab contains no live entries.
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Drops all live entries while bumping their generations so existing tokens
    /// cannot alias future insertions.
    pub(crate) fn clear(&mut self) {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.value.take().is_some() {
                slot.generation = next_generation();
                self.free_list.push(index);
            }
        }
        self.len = 0;
    }
}

type HandleMap = HashMap<TypeId, Rc<RefCell<dyn Any>>>;

/// The native loop dispatches callbacks on this thread. Install a fresh
/// store for its lifetime and restore the caller's store even during unwinding.
pub(crate) struct LoopScope(HandleMap);

impl Drop for LoopScope {
    fn drop(&mut self) {
        let retired = LOOP_HANDLE_SLABS.replace(std::mem::take(&mut self.0));
        drop(retired);
    }
}

thread_local! {
    /// Per-thread map from handle `TypeId` to an independently borrowable
    /// `RefCell<LoopSlab<T>>`. Cloning the inner `Rc` before borrowing drops
    /// the outer map borrow immediately so callbacks operating on one handle
    /// type can re-entrantly access a different handle type without panicking.
    static LOOP_HANDLE_SLABS: RefCell<HandleMap> =
        RefCell::new(HashMap::new());
}

fn get_or_init_slab_cell<T: 'static>() -> Rc<RefCell<dyn Any>> {
    LOOP_HANDLE_SLABS.with(|registry| {
        let mut map = registry.borrow_mut();
        let entry = map
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Rc::new(RefCell::new(LoopSlab::<T>::new())));
        Rc::clone(entry)
    })
}

/// Thread-local generational slab helpers for storing `!Send` native handles
/// (`HttpResponseStruct<SSL>`, `WebSocketStruct<SSL>`, `NativeApp`,
/// `ListenSocket`, etc.) on the Event Loop thread.
pub(crate) struct LoopHandleStore;

impl LoopHandleStore {
    pub(crate) fn enter() -> LoopScope {
        LoopScope(LOOP_HANDLE_SLABS.take())
    }

    fn with_slab<T: 'static, R>(f: impl FnOnce(&LoopSlab<T>) -> R) -> R {
        let cell = get_or_init_slab_cell::<T>();
        let any = cell.borrow();
        let slab = any
            .downcast_ref::<LoopSlab<T>>()
            .expect("TypeId-keyed slab must match T");
        f(slab)
    }

    fn with_slab_mut<T: 'static, R>(f: impl FnOnce(&mut LoopSlab<T>) -> R) -> R {
        let cell = get_or_init_slab_cell::<T>();
        let mut any = cell.borrow_mut();
        let slab = any
            .downcast_mut::<LoopSlab<T>>()
            .expect("TypeId-keyed slab must match T");
        f(slab)
    }

    /// Inserts a thread-affine handle on the current thread and returns its
    /// `LoopToken`.
    pub(crate) fn insert<T: 'static>(value: T) -> LoopToken<T> {
        let token = Self::with_slab_mut(|slab| slab.insert(Rc::new(RefCell::new(value))));
        LoopToken {
            index: token.index,
            generation: token.generation,
            _marker: PhantomData,
        }
    }

    /// Runs `f` with a shared reference to the handle addressed by `token` on
    /// the current thread, returning `None` if the token is stale or invalid.
    pub(crate) fn with<T: 'static, R>(token: LoopToken<T>, f: impl FnOnce(&T) -> R) -> Option<R> {
        let cell = Self::with_slab(|slab| slab.get(token.stored()).cloned())?;
        let handle = cell.try_borrow().ok()?;
        Some(f(&handle))
    }

    /// Runs `f` with a mutable reference to the handle addressed by `token` on
    /// the current thread, returning `None` if the token is stale or invalid.
    pub(crate) fn with_mut<T: 'static, R>(
        token: LoopToken<T>,
        f: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        let cell = Self::with_slab(|slab| slab.get(token.stored()).cloned())?;
        let mut handle = cell.try_borrow_mut().ok()?;
        Some(f(&mut handle))
    }

    /// Removes and returns the handle addressed by `token` on the current
    /// thread, immediately invalidating all copies of `token`.
    pub(crate) fn remove<T: 'static>(token: LoopToken<T>) -> Option<T> {
        // Invalidate immediately on reentrant close. If a callback still owns
        // a borrow it will release the value on exit.
        let cell = Self::with_slab_mut(|slab| slab.remove(token.stored()))?;
        Rc::try_unwrap(cell).ok().map(RefCell::into_inner)
    }

    /// Returns the number of live handles of type `T` stored on the current thread.
    #[cfg(test)]
    pub(crate) fn len<T: 'static>() -> usize {
        Self::with_slab::<Rc<RefCell<T>>, _>(|slab| slab.len())
    }

    /// Drops all live handles of type `T` on the current thread while keeping
    /// generation counters monotonic.
    #[cfg(test)]
    pub(crate) fn clear<T: 'static>() {
        Self::with_slab_mut::<Rc<RefCell<T>>, _>(|slab| slab.clear());
    }

    /// Clears the entire thread-local slab map, dropping all live handles of
    /// every type stored on the current thread.
    pub(crate) fn clear_all() {
        let cells: Vec<Rc<RefCell<dyn Any>>> = LOOP_HANDLE_SLABS.with(|registry| {
            let mut map = registry.borrow_mut();
            map.drain().map(|(_, cell)| cell).collect()
        });
        drop(cells);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    struct CountingWaker {
        wakes: AtomicUsize,
    }

    impl CountingWaker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                wakes: AtomicUsize::new(0),
            })
        }

        fn count(&self) -> usize {
            self.wakes.load(Ordering::SeqCst)
        }
    }

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn call_completing_before_first_await_poll_resolves_immediately() {
        // Regression test for the lost-wakeup deadlock: eager executor runs
        // the closure synchronously and sends on the oneshot before `rx.await`
        // is ever polled.
        let bridge = EventLoopBridge::new(TestLoopExecutor::eager());
        let result = bridge.call(|| 42usize).await;
        assert_eq!(result, Ok(42));
    }

    #[tokio::test]
    async fn nested_loop_scopes_cannot_resolve_each_others_tokens() {
        let _outer = LoopHandleStore::enter();
        let a = LoopHandleStore::insert(1);
        let b = {
            let _inner = LoopHandleStore::enter();
            let b = LoopHandleStore::insert(2);
            assert_eq!(LoopHandleStore::with(a, |v| *v), None);
            assert_eq!(LoopHandleStore::with(b, |v| *v), Some(2));
            b
        };
        assert_eq!(LoopHandleStore::with(b, |v| *v), None);
        assert_eq!(LoopHandleStore::remove(a), Some(1));
    }

    #[tokio::test]
    async fn saturated_dispatch_obeys_policy_and_recovers() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let mut bridge = EventLoopBridge::from_arc(executor.clone());
        bridge.set_limit(1);
        let mut first = Box::pin(bridge.call(|| 1));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert_eq!(bridge.try_call(|| 2).await, Err(LoopError::Saturated));
        let mut timed = bridge.clone();
        timed.policy = DispatchPolicy::Timeout(std::time::Duration::from_millis(5));
        assert_eq!(timed.call(|| 3).await, Err(LoopError::TimedOut));
        assert_eq!(executor.pending_count(), 1);
        executor.run_all();
        assert_eq!(first.await, Ok(1));
        assert_eq!(bridge.pending.available_permits(), 1);
    }

    #[tokio::test]
    async fn dispatch_budget_survives_cancellation_and_reserves_cleanup() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let mut bridge = EventLoopBridge::from_arc(executor.clone());
        bridge.set_limit(1);
        let mut first = Box::pin(bridge.cancellable(|| panic!("cancelled")));
        assert!(futures_util::poll!(&mut first).is_pending());
        drop(first);
        let mut second = Box::pin(bridge.call(|| 42));
        assert!(futures_util::poll!(&mut second).is_pending());
        assert_eq!(executor.pending_count(), 1);
        bridge.defer(|| {}).unwrap();
        assert_eq!(executor.pending_count(), 2);
        executor.run_next();
        assert!(futures_util::poll!(&mut second).is_pending());
        executor.run_all();
        assert_eq!(second.await, Ok(42));
        assert_eq!(bridge.pending.available_permits(), 1);
    }

    #[tokio::test]
    async fn call_completing_after_first_await_poll_wakes_and_resolves() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let bridge = EventLoopBridge::from_arc(Arc::clone(&executor));

        let mut fut = Box::pin(bridge.call(|| "hello from loop".to_string()));
        let counting_waker = CountingWaker::new();
        let waker = Waker::from(Arc::clone(&counting_waker));
        let mut cx = Context::from_waker(&waker);

        // First poll schedules the closure and parks on `rx.await`.
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(executor.pending_count(), 1);
        assert_eq!(counting_waker.count(), 0);

        // Running the queued closure sends the result and wakes the task.
        assert!(executor.run_next());
        assert_eq!(executor.pending_count(), 0);
        assert_eq!(counting_waker.count(), 1);

        // Second poll resolves immediately with the typed value.
        assert_eq!(
            fut.as_mut().poll(&mut cx),
            Poll::Ready(Ok("hello from loop".to_string()))
        );
    }

    #[tokio::test]
    async fn dropping_call_future_before_completion_does_not_panic_or_leak() {
        struct DropTracker(Arc<AtomicBool>);
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let executor = Arc::new(TestLoopExecutor::queued());
        let bridge = EventLoopBridge::from_arc(Arc::clone(&executor));
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_flag = Arc::clone(&dropped);

        let counting_waker = CountingWaker::new();
        let waker = Waker::from(Arc::clone(&counting_waker));
        let mut cx = Context::from_waker(&waker);

        {
            let mut fut = Box::pin(bridge.call(move || DropTracker(dropped_flag)));
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(executor.pending_count(), 1);
            // `fut` (and its oneshot Receiver) is dropped here before completion.
        }

        // Executing the deferred closure after the caller dropped its future
        // must not panic and must drop the produced value cleanly.
        assert!(executor.run_next());
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dispatch_after_mark_closed_returns_closed_error() {
        let bridge = EventLoopBridge::new(TestLoopExecutor::eager());
        assert!(!bridge.is_closed());

        bridge.mark_closed();
        assert!(bridge.is_closed());

        let defer_err = bridge.defer(|| panic!("must not run after close"));
        assert_eq!(defer_err, Err(LoopError::Closed));

        let call_err = bridge.call(|| 123).await;
        assert_eq!(call_err, Err(LoopError::Closed));
    }

    #[tokio::test]
    async fn dropping_pending_closures_on_shutdown_returns_closed_error() {
        let executor = Arc::new(TestLoopExecutor::queued());
        let bridge = EventLoopBridge::from_arc(Arc::clone(&executor));

        let mut fut = Box::pin(bridge.call(|| 99));
        let counting_waker = CountingWaker::new();
        let waker = Waker::from(Arc::clone(&counting_waker));
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        assert_eq!(executor.pending_count(), 1);

        // Simulate Event Loop shutdown discarding unexecuted callbacks.
        bridge.mark_closed();
        assert_eq!(executor.drop_pending(), 1);

        assert_eq!(
            fut.as_mut().poll(&mut cx),
            Poll::Ready(Err(LoopError::Closed))
        );
    }

    #[tokio::test]
    async fn panic_inside_deferred_closure_returns_panicked_error() {
        let eager_bridge = EventLoopBridge::new(TestLoopExecutor::eager());
        let res: Result<usize, LoopError> = eager_bridge
            .call(|| -> usize {
                panic!("boom on event loop");
            })
            .await;
        assert_eq!(res, Err(LoopError::Panicked));

        // Subsequent calls still work cleanly after a caught panic.
        assert_eq!(eager_bridge.call(|| 7usize).await, Ok(7));

        // Also verify panic containment in queued mode.
        let executor = Arc::new(TestLoopExecutor::queued());
        let queued_bridge = EventLoopBridge::from_arc(Arc::clone(&executor));
        let handle = tokio::spawn(async move {
            queued_bridge
                .call(|| -> usize {
                    panic!("queued boom");
                })
                .await
        });
        tokio::task::yield_now().await;
        assert_eq!(executor.run_all(), 1);
        assert_eq!(handle.await.unwrap(), Err(LoopError::Panicked));
    }

    #[test]
    fn model_admission_and_shutdown() {
        // Model the gate protocol independently of the native FFI.
        loom::model(|| {
            use loom::sync::{Arc, RwLock};
            let gate = Arc::new(RwLock::new(false));
            let dispatch = gate.clone();
            let caller = loom::thread::spawn(move || {
                let read = dispatch.read().unwrap();
                if !*read {
                    loom::thread::yield_now();
                    assert!(!*read);
                }
            });
            *gate.write().unwrap() = true;
            caller.join().unwrap();
            assert!(*gate.read().unwrap());
        });
    }

    #[test]
    fn nested_remove_invalidates_before_callback_finishes() {
        let token = LoopHandleStore::insert(41u32);
        LoopHandleStore::with_mut(token, |v| {
            assert!(LoopHandleStore::remove(token).is_none());
            let next = LoopHandleStore::insert(9u32);
            assert_eq!(LoopHandleStore::remove(next), Some(9));
            *v += 1;
        })
        .unwrap();
        assert_eq!(LoopHandleStore::with(token, |v| *v), None);
    }

    #[test]
    fn loop_slab_insert_get_get_mut_remove_and_generation_bump() {
        let mut slab: LoopSlab<String> = LoopSlab::new();
        assert!(slab.is_empty());
        assert_eq!(slab.len(), 0);

        let tok1 = slab.insert("first".to_string());
        assert_eq!(slab.len(), 1);
        assert_eq!(slab.get(tok1).map(String::as_str), Some("first"));

        if let Some(val) = slab.get_mut(tok1) {
            val.push_str("_edited");
        }
        assert_eq!(slab.get(tok1).map(String::as_str), Some("first_edited"));

        // First remove succeeds; second remove with the same token returns None.
        assert_eq!(slab.remove(tok1).as_deref(), Some("first_edited"));
        assert!(slab.is_empty());
        assert_eq!(slab.remove(tok1), None);
        assert_eq!(slab.get(tok1), None);
        assert_eq!(slab.get_mut(tok1), None);

        // Reusing the vacated slot must bump the generation so `tok1` stays invalid.
        let tok2 = slab.insert("second".to_string());
        assert_eq!(tok2.index(), tok1.index());
        assert_ne!(tok2.generation(), tok1.generation());
        assert_ne!(tok1, tok2);

        assert_eq!(slab.get(tok1), None);
        assert_eq!(slab.get_mut(tok1), None);
        assert_eq!(slab.remove(tok1), None);
        assert_eq!(slab.get(tok2).map(String::as_str), Some("second"));
        assert_eq!(slab.len(), 1);
    }

    #[test]
    fn loop_token_for_non_send_type_is_send_sync_copy_and_hashable() {
        fn assert_send_sync_copy<T: Send + Sync + Copy + Eq + Hash + fmt::Debug>() {}
        assert_send_sync_copy::<LoopToken<Rc<()>>>();
        assert_send_sync_copy::<LoopToken<Rc<Cell<usize>>>>();

        let mut slab: LoopSlab<Rc<Cell<usize>>> = LoopSlab::new();
        let a = slab.insert(Rc::new(Cell::new(1)));
        let b = slab.insert(Rc::new(Cell::new(2)));

        let mut set = HashSet::new();
        set.insert(a);
        set.insert(b);
        assert_eq!(set.len(), 2);
        assert!(set.contains(&a));
    }

    #[test]
    fn loop_handle_store_isolates_types_and_supports_non_send_handles() {
        struct HandleA(Rc<Cell<u32>>);
        struct HandleB(Rc<Cell<u32>>);

        LoopHandleStore::clear::<HandleA>();
        LoopHandleStore::clear::<HandleB>();

        let tok_a = LoopHandleStore::insert(HandleA(Rc::new(Cell::new(10))));
        let tok_b = LoopHandleStore::insert(HandleB(Rc::new(Cell::new(20))));

        // Re-entrantly access HandleB while holding a borrow on HandleA.
        let sum = LoopHandleStore::with(tok_a, |a| {
            LoopHandleStore::with_mut(tok_b, |b| {
                b.0.set(b.0.get() + 5);
                a.0.get() + b.0.get()
            })
        });
        assert_eq!(sum, Some(Some(35)));

        assert!(LoopHandleStore::remove(tok_a).is_some());
        assert!(LoopHandleStore::remove(tok_a).is_none());
        assert_eq!(LoopHandleStore::with(tok_a, |a| a.0.get()), None);

        LoopHandleStore::clear::<HandleB>();
        assert_eq!(LoopHandleStore::len::<HandleB>(), 0);
        assert_eq!(LoopHandleStore::with(tok_b, |b| b.0.get()), None);
    }

    #[test]
    fn close_app_close_listen_socket_and_clear_all() {
        struct TrackedA(Rc<Cell<usize>>);
        impl Drop for TrackedA {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        struct TrackedB(Rc<Cell<usize>>);
        impl Drop for TrackedB {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        // Verify `clear_all` drops every handle type stored on the current thread.
        let drops = Rc::new(Cell::new(0));
        let tok_a = LoopHandleStore::insert(TrackedA(Rc::clone(&drops)));
        let tok_b = LoopHandleStore::insert(TrackedB(Rc::clone(&drops)));
        assert_eq!(LoopHandleStore::len::<TrackedA>(), 1);
        assert_eq!(LoopHandleStore::len::<TrackedB>(), 1);

        LoopHandleStore::clear_all();
        assert_eq!(drops.get(), 2);
        assert_eq!(LoopHandleStore::len::<TrackedA>(), 0);
        assert_eq!(LoopHandleStore::len::<TrackedB>(), 0);
        assert!(LoopHandleStore::remove(tok_a).is_none());
        assert!(LoopHandleStore::remove(tok_b).is_none());

        // Verify `close_app` and `close_listen_socket` schedule work onto the
        // executor when open, handle stale tokens cleanly, and reject dispatches
        // after `mark_closed`.
        let executor = Arc::new(TestLoopExecutor::queued());
        let bridge = EventLoopBridge::from_arc(Arc::clone(&executor));

        let stale_app_token: LoopToken<NativeApp> = LoopToken {
            index: 99,
            generation: 1,
            _marker: PhantomData,
        };
        let stale_socket_token: LoopToken<ListenSocket> = LoopToken {
            index: 99,
            generation: 1,
            _marker: PhantomData,
        };

        assert_eq!(bridge.close_app(stale_app_token), Ok(()));
        assert_eq!(bridge.close_listen_socket(stale_socket_token), Ok(()));
        assert_eq!(executor.pending_count(), 2);
        assert_eq!(executor.run_all(), 2);

        bridge.mark_closed();
        assert_eq!(bridge.close_app(stale_app_token), Err(LoopError::Closed));
        assert_eq!(
            bridge.close_listen_socket(stale_socket_token),
            Err(LoopError::Closed)
        );
    }
}
