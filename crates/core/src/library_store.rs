//! The camera library's link to its storage worker, kept apart from any
//! window so its rules can be tested without a GUI: changes wait until the
//! library has loaded and run one at a time, and a failed change reloads the
//! library, in case the store committed part of it, before it is reported.
//!
//! Answers are handled on the frontend's main loop, which the frontend lends
//! through a [`Spawner`].

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::mpsc;

use tokio::sync::oneshot;

use crate::storage::{Source, SourceStore, StorageError};

/// Runs a future on the frontend's main loop, which polls it on the thread
/// that spawned it.
pub type Spawner = Rc<dyn Fn(Pin<Box<dyn Future<Output = ()>>>)>;

pub type StoreResult<T> = Result<T, String>;

/// Where the worker sends its answer.
pub type Reply<T> = oneshot::Sender<StoreResult<T>>;

/// A pending answer, which [`await_store`] waits for.
pub type Answer<T> = oneshot::Receiver<StoreResult<T>>;

pub enum StoreRequest {
    Load(Reply<Vec<Source>>),
    Insert(Source, Reply<()>),
    Update(Source, Reply<()>),
    Remove(u64, Reply<()>),
}

const UNAVAILABLE: &str = "Camera library is not available. Retry loading it.";
const ALREADY_LOADING: &str = "Camera library is already loading. Try again.";

/// Starts the thread that owns the store. The store is opened by the first
/// load, and by every load after one that failed to open it; changes before
/// then are refused.
pub fn start_store_worker<S, F>(mut open: F) -> Option<mpsc::Sender<StoreRequest>>
where
    S: SourceStore + 'static,
    F: FnMut() -> Result<S, StorageError> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("camera-library".into())
        .spawn(move || {
            let mut store: Option<S> = None;
            while let Ok(request) = rx.recv() {
                match request {
                    StoreRequest::Load(reply) => {
                        let result = (|| {
                            if store.is_none() {
                                store = Some(open().map_err(|e| e.to_string())?);
                            }
                            store.as_ref().unwrap().list().map_err(|e| e.to_string())
                        })();
                        let _ = reply.send(result);
                    }
                    StoreRequest::Insert(source, reply) => {
                        let result = store
                            .as_mut()
                            .ok_or_else(|| UNAVAILABLE.to_owned())
                            .and_then(|store| store.insert(source).map_err(|e| e.to_string()));
                        let _ = reply.send(result);
                    }
                    StoreRequest::Update(source, reply) => {
                        let result = store
                            .as_mut()
                            .ok_or_else(|| UNAVAILABLE.to_owned())
                            .and_then(|store| store.update(source).map_err(|e| e.to_string()));
                        let _ = reply.send(result);
                    }
                    StoreRequest::Remove(id, reply) => {
                        let result = store
                            .as_mut()
                            .ok_or_else(|| UNAVAILABLE.to_owned())
                            .and_then(|store| store.remove(id).map_err(|e| e.to_string()));
                        let _ = reply.send(result);
                    }
                }
            }
        })
        .ok()?;
    Some(tx)
}

/// Calls `callback` on the main loop once the worker answers.
pub fn await_store<T: 'static>(
    spawn: &Spawner,
    answer: Answer<T>,
    callback: impl FnOnce(StoreResult<T>) + 'static,
) {
    spawn(Box::pin(async move {
        callback(answer.await.unwrap_or_else(|_| {
            Err("Camera library worker stopped. Restart the application and try again.".to_owned())
        }));
    }));
}

pub fn failed_operation(message: &str) -> Answer<()> {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(Err(message.to_owned()));
    rx
}

/// The library's view of its store, used on the main loop.
pub struct LibraryStore {
    spawn: Spawner,
    worker: Option<mpsc::Sender<StoreRequest>>,
    /// The library has loaded, so changes can be saved.
    ready: Cell<bool>,
    /// A change is being saved, or reported after a reload.
    busy: Cell<bool>,
    /// A load or reload runs.
    loading: Cell<bool>,
}

impl LibraryStore {
    pub fn new(worker: Option<mpsc::Sender<StoreRequest>>, spawn: Spawner) -> Rc<Self> {
        Rc::new(Self {
            spawn,
            worker,
            ready: Cell::new(false),
            busy: Cell::new(false),
            loading: Cell::new(false),
        })
    }

    /// Whether a change can start now.
    pub fn can_change(&self) -> bool {
        self.ready.get() && !self.busy.get()
    }

    pub fn is_loading(&self) -> bool {
        self.loading.get()
    }

    /// Loads the library from scratch: changes are refused until a load
    /// succeeds. `done` gets the cameras or an error, also when another load
    /// already runs.
    pub fn load(self: &Rc<Self>, done: impl FnOnce(StoreResult<Vec<Source>>) + 'static) {
        if self.loading.get() {
            done(Err(ALREADY_LOADING.to_owned()));
            return;
        }
        self.ready.set(false);
        self.fetch(done);
    }

    /// Asks the worker for the cameras. The library is ready once that
    /// succeeds; a failure leaves it as it was.
    fn fetch(self: &Rc<Self>, done: impl FnOnce(StoreResult<Vec<Source>>) + 'static) {
        if self.loading.replace(true) {
            done(Err(ALREADY_LOADING.to_owned()));
            return;
        }
        let (tx, rx) = oneshot::channel();
        if let Some(worker) = &self.worker {
            let _ = worker.send(StoreRequest::Load(tx));
        }
        let store = Rc::clone(self);
        await_store(&self.spawn, rx, move |result| {
            store.loading.set(false);
            if result.is_ok() {
                store.ready.set(true);
            }
            done(result);
        });
    }

    /// Saves a change, calling `saved` once it is stored. A failed change
    /// reloads the library, passing its cameras to `reloaded`, and is
    /// reported only after that; no other change starts in the meantime.
    pub fn change(
        self: &Rc<Self>,
        make_request: impl FnOnce(Reply<()>) -> StoreRequest,
        saved: impl FnOnce() + 'static,
        reloaded: impl FnOnce(Vec<Source>) + 'static,
    ) -> Answer<()> {
        if !self.ready.get() {
            return failed_operation(
                "Camera library is unavailable. Retry loading it; if a dialog is open, close it first.",
            );
        }
        if self.busy.replace(true) {
            return failed_operation("Wait for the camera change to finish, then try again.");
        }
        let (tx, rx) = oneshot::channel();
        if let Some(worker) = &self.worker {
            let _ = worker.send(make_request(tx));
        }
        let (done, result) = oneshot::channel();
        let store = Rc::clone(self);
        await_store(&self.spawn, rx, move |outcome| match outcome {
            Ok(()) => {
                saved();
                store.busy.set(false);
                let _ = done.send(Ok(()));
            }
            Err(error) => {
                let after_reload = Rc::clone(&store);
                // If the reload fails too, the library keeps its cameras.
                store.fetch(move |result| {
                    if let Ok(sources) = result {
                        reloaded(sources);
                    }
                    after_reload.busy.set(false);
                    let _ = done.send(Err(error));
                });
            }
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::storage::MemoryStore;

    /// What the test store does next.
    #[derive(Default)]
    struct Faults {
        /// Opening the store fails.
        open: bool,
        /// Listing the cameras fails.
        list: bool,
        /// Saving a change fails, after committing it.
        save: bool,
        /// Requests the worker received.
        requests: Vec<&'static str>,
    }

    type Shared = Arc<Mutex<Faults>>;

    struct TestStore {
        cameras: MemoryStore,
        faults: Shared,
    }

    impl TestStore {
        fn fail(&self, kind: &'static str, failing: bool) -> Result<(), StorageError> {
            let mut faults = self.faults.lock().unwrap();
            faults.requests.push(kind);
            if failing {
                Err(format!("{kind} failed").into())
            } else {
                Ok(())
            }
        }
    }

    impl SourceStore for TestStore {
        fn list(&self) -> Result<Vec<Source>, StorageError> {
            let failing = self.faults.lock().unwrap().list;
            self.fail("list", failing)?;
            self.cameras.list()
        }
        fn insert(&mut self, source: Source) -> Result<(), StorageError> {
            self.cameras.insert(source)?;
            let failing = self.faults.lock().unwrap().save;
            self.fail("insert", failing)
        }
        fn update(&mut self, source: Source) -> Result<(), StorageError> {
            self.cameras.update(source)?;
            let failing = self.faults.lock().unwrap().save;
            self.fail("update", failing)
        }
        fn remove(&mut self, id: u64) -> Result<(), StorageError> {
            self.cameras.remove(id)?;
            let failing = self.faults.lock().unwrap().save;
            self.fail("remove", failing)
        }
    }

    fn worker(faults: &Shared) -> mpsc::Sender<StoreRequest> {
        let faults = Arc::clone(faults);
        start_store_worker(move || {
            let failing = faults.lock().unwrap().open;
            faults.lock().unwrap().requests.push("open");
            if failing {
                return Err("open failed".into());
            }
            Ok(TestStore {
                cameras: MemoryStore::default(),
                faults: Arc::clone(&faults),
            })
        })
        .unwrap()
    }

    fn camera(id: u64) -> Source {
        Source {
            id,
            name: format!("Camera {id}"),
            address: "http://192.0.2.1".into(),
            username: String::new(),
            password: String::new(),
            model: String::new(),
            serial: String::new(),
            profiles: Vec::new(),
            selected_profile: None,
            needs_credentials: false,
            invalid_address: false,
        }
    }

    /// Runs `test` on a main loop of its own: the current thread, where the
    /// store's spawned tasks run too.
    fn with_main_loop<F: Future>(test: F) -> F::Output {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, test)
    }

    fn spawner() -> Spawner {
        Rc::new(|future| {
            tokio::task::spawn_local(future);
        })
    }

    /// Waits on the test's main loop until `rx` has an answer.
    async fn wait<T>(rx: oneshot::Receiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .expect("no answer")
            .expect("no answer")
    }

    /// Loads the library and waits for the ids of its cameras. Sources hold
    /// passwords, so they are compared by id.
    async fn load(store: &Rc<LibraryStore>) -> StoreResult<Vec<u64>> {
        let (tx, rx) = oneshot::channel();
        store.load(move |result| tx.send(result.map(|sources| ids(&sources))).unwrap());
        wait(rx).await
    }

    fn ids(sources: &[Source]) -> Vec<u64> {
        sources.iter().map(|source| source.id).collect()
    }

    #[test]
    fn worker_refuses_changes_until_the_store_opens() {
        let faults = Shared::default();
        faults.lock().unwrap().open = true;
        let worker = worker(&faults);
        let (tx, rx) = oneshot::channel();
        worker.send(StoreRequest::Load(tx)).unwrap();
        assert_eq!(
            rx.blocking_recv().unwrap().map(|s| ids(&s)),
            Err("open failed".into())
        );
        for request in [
            StoreRequest::Insert as fn(Source, _) -> StoreRequest,
            StoreRequest::Update,
        ] {
            let (tx, rx) = oneshot::channel();
            worker.send(request(camera(1), tx)).unwrap();
            assert_eq!(rx.blocking_recv().unwrap().unwrap_err(), UNAVAILABLE);
        }
        let (tx, rx) = oneshot::channel();
        worker.send(StoreRequest::Remove(1, tx)).unwrap();
        assert_eq!(rx.blocking_recv().unwrap().unwrap_err(), UNAVAILABLE);

        // The next load tries to open the store again.
        faults.lock().unwrap().open = false;
        let (tx, rx) = oneshot::channel();
        worker.send(StoreRequest::Load(tx)).unwrap();
        assert_eq!(rx.blocking_recv().unwrap().map(|s| ids(&s)), Ok(Vec::new()));
        let (tx, rx) = oneshot::channel();
        worker.send(StoreRequest::Insert(camera(1), tx)).unwrap();
        assert_eq!(rx.blocking_recv().unwrap(), Ok(()));
        assert_eq!(
            faults.lock().unwrap().requests,
            ["open", "open", "list", "insert"]
        );
    }

    // The library's checks share one test, as each builds on the last.
    #[test]
    fn failed_loads_and_changes_keep_the_library_consistent() {
        with_main_loop(async {
            let faults = Shared::default();
            faults.lock().unwrap().open = true;
            let store = LibraryStore::new(Some(worker(&faults)), spawner());

            // Nothing can change before the library has loaded.
            let refused = store.change(
                |tx| StoreRequest::Insert(camera(1), tx),
                || panic!("saved before loading"),
                |_| panic!("reloaded before loading"),
            );
            assert!(wait(refused).await.unwrap_err().contains("unavailable"));
            assert!(!store.can_change());

            // A failed load leaves it unavailable, and loading again retries.
            assert_eq!(load(&store).await, Err("open failed".into()));
            assert!(!store.can_change() && !store.is_loading());
            faults.lock().unwrap().open = false;
            assert_eq!(load(&store).await, Ok(Vec::new()));
            assert!(store.can_change());

            // A second load while one runs is refused without a request.
            let (tx, rx) = oneshot::channel();
            store.load(move |result| tx.send(result.is_ok()).unwrap());
            let (again_tx, mut again) = oneshot::channel();
            store.load(move |result| again_tx.send(result.map(|s| ids(&s))).unwrap());
            assert_eq!(again.try_recv().unwrap(), Err(ALREADY_LOADING.into()));
            assert!(!store.can_change(), "changes are allowed while loading");
            assert!(wait(rx).await);

            // A successful change.
            let saved = Rc::new(Cell::new(false));
            let flag = Rc::clone(&saved);
            let first = store.change(
                |tx| StoreRequest::Insert(camera(1), tx),
                move || flag.set(true),
                |_| panic!("reloaded after a successful change"),
            );
            // Only one change runs at a time.
            let second = store.change(
                |tx| StoreRequest::Insert(camera(2), tx),
                || panic!("saved a second change"),
                |_| panic!("reloaded for a second change"),
            );
            assert!(wait(second).await.unwrap_err().contains("Wait"));
            assert_eq!(wait(first).await, Ok(()));
            assert!(saved.get() && store.can_change());

            // A failed change that the store still committed is reported
            // after a reload shows it, and holds other changes until then.
            faults.lock().unwrap().save = true;
            let reloaded = Rc::new(RefCell::new(None));
            let slot = Rc::clone(&reloaded);
            let watched = Rc::clone(&store);
            let failed = store.change(
                |tx| StoreRequest::Insert(camera(2), tx),
                || panic!("saved a failed change"),
                move |sources| {
                    // The change is reported only after this, so others are
                    // still held back.
                    *slot.borrow_mut() = Some((ids(&sources), watched.can_change()));
                },
            );
            assert_eq!(wait(failed).await.unwrap_err(), "insert failed");
            assert_eq!(
                *reloaded.borrow(),
                Some((vec![1, 2], false)),
                "the reload did not hold other changes"
            );
            assert!(store.can_change());

            // If the reload fails too, the library keeps its cameras and
            // stays usable.
            faults.lock().unwrap().list = true;
            let failed = store.change(
                |tx| StoreRequest::Remove(1, tx),
                || panic!("saved a failed change"),
                |_| panic!("reloaded from a failed list"),
            );
            assert_eq!(wait(failed).await.unwrap_err(), "remove failed");
            assert!(store.can_change());
            assert_eq!(
                faults.lock().unwrap().requests,
                [
                    "open", "open", "list", "list", "insert", "insert", "list", "remove", "list"
                ]
            );
        });
    }

    #[test]
    fn a_stopped_worker_is_reported() {
        with_main_loop(async {
            let store = LibraryStore::new(None, spawner());
            assert!(load(&store).await.unwrap_err().contains("worker stopped"));
            assert!(!store.can_change());
        });
    }
}
