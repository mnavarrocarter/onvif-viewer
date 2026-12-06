//! The camera library's link to its storage worker, kept apart from the
//! window so its rules can be tested without GTK: changes wait until the
//! library has loaded and run one at a time, and a failed change reloads the
//! library, in case the store committed part of it, before it is reported.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use adw::glib;

use crate::storage::{Source, SourceStore, StorageError};

pub(crate) type StoreResult<T> = Result<T, String>;

pub(crate) enum StoreRequest {
    Load(mpsc::Sender<StoreResult<Vec<Source>>>),
    Insert(Source, mpsc::Sender<StoreResult<()>>),
    Update(Source, mpsc::Sender<StoreResult<()>>),
    Remove(u64, mpsc::Sender<StoreResult<()>>),
}

const UNAVAILABLE: &str = "Camera library is not available. Retry loading it.";
const ALREADY_LOADING: &str = "Camera library is already loading. Try again.";

/// Starts the thread that owns the store. The store is opened by the first
/// load, and by every load after one that failed to open it; changes before
/// then are refused.
pub(crate) fn start_store_worker<S, F>(mut open: F) -> Option<mpsc::Sender<StoreRequest>>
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

/// Calls `callback` on the main loop with the worker's answer.
pub(crate) fn await_store<T: 'static>(
    rx: mpsc::Receiver<StoreResult<T>>,
    callback: impl FnOnce(StoreResult<T>) + 'static,
) {
    let mut callback = Some(callback);
    glib::timeout_add_local(Duration::from_millis(50), move || {
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => Err(
                "Camera library worker stopped. Restart the application and try again.".to_owned(),
            ),
        };
        callback.take().unwrap()(result);
        glib::ControlFlow::Break
    });
}

pub(crate) fn failed_operation(message: &str) -> mpsc::Receiver<StoreResult<()>> {
    let (tx, rx) = mpsc::channel();
    let _ = tx.send(Err(message.to_owned()));
    rx
}

/// The library's view of its store, used on the main loop.
pub(crate) struct LibraryStore {
    worker: Option<mpsc::Sender<StoreRequest>>,
    /// The library has loaded, so changes can be saved.
    ready: Cell<bool>,
    /// A change is being saved, or reported after a reload.
    busy: Cell<bool>,
    /// A load or reload runs.
    loading: Cell<bool>,
}

impl LibraryStore {
    pub(crate) fn new(worker: Option<mpsc::Sender<StoreRequest>>) -> Rc<Self> {
        Rc::new(Self {
            worker,
            ready: Cell::new(false),
            busy: Cell::new(false),
            loading: Cell::new(false),
        })
    }

    /// Whether a change can start now.
    pub(crate) fn can_change(&self) -> bool {
        self.ready.get() && !self.busy.get()
    }

    pub(crate) fn is_loading(&self) -> bool {
        self.loading.get()
    }

    /// Loads the library from scratch: changes are refused until a load
    /// succeeds. `done` gets the cameras or an error, also when another load
    /// already runs.
    pub(crate) fn load(self: &Rc<Self>, done: impl FnOnce(StoreResult<Vec<Source>>) + 'static) {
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
        let (tx, rx) = mpsc::channel();
        if let Some(worker) = &self.worker {
            let _ = worker.send(StoreRequest::Load(tx));
        }
        let store = Rc::clone(self);
        await_store(rx, move |result| {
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
    pub(crate) fn change(
        self: &Rc<Self>,
        make_request: impl FnOnce(mpsc::Sender<StoreResult<()>>) -> StoreRequest,
        saved: impl FnOnce() + 'static,
        reloaded: impl FnOnce(Vec<Source>) + 'static,
    ) -> mpsc::Receiver<StoreResult<()>> {
        if !self.ready.get() {
            return failed_operation(
                "Camera library is unavailable. Retry loading it; if a dialog is open, close it first.",
            );
        }
        if self.busy.replace(true) {
            return failed_operation("Wait for the camera change to finish, then try again.");
        }
        let (tx, rx) = mpsc::channel();
        if let Some(worker) = &self.worker {
            let _ = worker.send(make_request(tx));
        }
        let (done, result) = mpsc::channel();
        let store = Rc::clone(self);
        await_store(rx, move |outcome| match outcome {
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

    use super::*;
    use crate::storage::MemoryStore;
    use crate::timer::with_main_context;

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

    /// Runs the main loop until `rx` has an answer.
    fn wait<T>(context: &glib::MainContext, rx: &mpsc::Receiver<T>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(value) = rx.try_recv() {
                return value;
            }
            assert!(std::time::Instant::now() < deadline, "no answer");
            context.iteration(true);
        }
    }

    /// Loads the library and waits for the ids of its cameras. Sources hold
    /// passwords, so they are compared by id.
    fn load(context: &glib::MainContext, store: &Rc<LibraryStore>) -> StoreResult<Vec<u64>> {
        let (tx, rx) = mpsc::channel();
        store.load(move |result| tx.send(result.map(|sources| ids(&sources))).unwrap());
        wait(context, &rx)
    }

    fn ids(sources: &[Source]) -> Vec<u64> {
        sources.iter().map(|source| source.id).collect()
    }

    #[test]
    fn worker_refuses_changes_until_the_store_opens() {
        let faults = Shared::default();
        faults.lock().unwrap().open = true;
        let worker = worker(&faults);
        let (tx, rx) = mpsc::channel();
        worker.send(StoreRequest::Load(tx)).unwrap();
        assert_eq!(
            rx.recv().unwrap().map(|s| ids(&s)),
            Err("open failed".into())
        );
        for request in [
            StoreRequest::Insert as fn(Source, _) -> StoreRequest,
            StoreRequest::Update,
        ] {
            let (tx, rx) = mpsc::channel();
            worker.send(request(camera(1), tx)).unwrap();
            assert_eq!(rx.recv().unwrap().unwrap_err(), UNAVAILABLE);
        }
        let (tx, rx) = mpsc::channel();
        worker.send(StoreRequest::Remove(1, tx)).unwrap();
        assert_eq!(rx.recv().unwrap().unwrap_err(), UNAVAILABLE);

        // The next load tries to open the store again.
        faults.lock().unwrap().open = false;
        let (tx, rx) = mpsc::channel();
        worker.send(StoreRequest::Load(tx)).unwrap();
        assert_eq!(rx.recv().unwrap().map(|s| ids(&s)), Ok(Vec::new()));
        let (tx, rx) = mpsc::channel();
        worker.send(StoreRequest::Insert(camera(1), tx)).unwrap();
        assert_eq!(rx.recv().unwrap(), Ok(()));
        assert_eq!(
            faults.lock().unwrap().requests,
            ["open", "open", "list", "insert"]
        );
    }

    // The main loop is shared, so the library's checks share one test.
    #[test]
    fn failed_loads_and_changes_keep_the_library_consistent() {
        with_main_context(|context| {
            let faults = Shared::default();
            faults.lock().unwrap().open = true;
            let store = LibraryStore::new(Some(worker(&faults)));

            // Nothing can change before the library has loaded.
            let refused = store.change(
                |tx| StoreRequest::Insert(camera(1), tx),
                || panic!("saved before loading"),
                |_| panic!("reloaded before loading"),
            );
            assert!(wait(context, &refused).unwrap_err().contains("unavailable"));
            assert!(!store.can_change());

            // A failed load leaves it unavailable, and loading again retries.
            assert_eq!(load(context, &store), Err("open failed".into()));
            assert!(!store.can_change() && !store.is_loading());
            faults.lock().unwrap().open = false;
            assert_eq!(load(context, &store), Ok(Vec::new()));
            assert!(store.can_change());

            // A second load while one runs is refused without a request.
            let (tx, rx) = mpsc::channel();
            store.load(move |result| tx.send(result.is_ok()).unwrap());
            let (again_tx, again) = mpsc::channel();
            store.load(move |result| again_tx.send(result.map(|s| ids(&s))).unwrap());
            assert_eq!(again.try_recv().unwrap(), Err(ALREADY_LOADING.into()));
            assert!(!store.can_change(), "changes are allowed while loading");
            assert!(wait(context, &rx));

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
            assert!(wait(context, &second).unwrap_err().contains("Wait"));
            assert_eq!(wait(context, &first), Ok(()));
            assert!(saved.get() && store.can_change());

            // A failed change that the store still committed is reported
            // after a reload shows it, and holds other changes until then.
            faults.lock().unwrap().save = true;
            let reloaded = Rc::new(RefCell::new(None));
            let slot = Rc::clone(&reloaded);
            let failed = store.change(
                |tx| StoreRequest::Insert(camera(2), tx),
                || panic!("saved a failed change"),
                move |sources| *slot.borrow_mut() = Some(ids(&sources)),
            );
            let mut held = false;
            let error = loop {
                if let Ok(result) = failed.try_recv() {
                    break result.unwrap_err();
                }
                held |= store.is_loading() && !store.can_change();
                context.iteration(true);
            };
            assert!(held, "the reload did not hold other changes");
            assert_eq!(error, "insert failed");
            assert_eq!(*reloaded.borrow(), Some(vec![1, 2]));
            assert!(store.can_change());

            // If the reload fails too, the library keeps its cameras and
            // stays usable.
            faults.lock().unwrap().list = true;
            let failed = store.change(
                |tx| StoreRequest::Remove(1, tx),
                || panic!("saved a failed change"),
                |_| panic!("reloaded from a failed list"),
            );
            assert_eq!(wait(context, &failed).unwrap_err(), "remove failed");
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
        with_main_context(|context| {
            let store = LibraryStore::new(None);
            assert!(
                load(context, &store)
                    .unwrap_err()
                    .contains("worker stopped")
            );
            assert!(!store.can_change());
        });
    }
}
