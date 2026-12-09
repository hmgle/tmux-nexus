use std::{
    collections::HashMap,
    sync::{mpsc, Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
};

#[derive(Clone, Debug, Default)]
pub struct PreviewContent {
    pub text: String,
    pub focus_line: Option<usize>,
}

impl PreviewContent {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            focus_line: None,
        }
    }

    pub fn focused(text: impl Into<String>, focus_line: usize) -> Self {
        Self {
            text: text.into(),
            focus_line: Some(focus_line),
        }
    }
}

pub enum PreviewProvider {
    None,
    Sync(Box<dyn Fn(usize) -> PreviewContent>),
    Async(Box<dyn Fn(usize) -> PreviewContent + Send + 'static>),
}

struct WorkerSlot {
    pending: Option<usize>,
    closed: bool,
}

struct AsyncPreviewWorker {
    slot: Arc<(Mutex<WorkerSlot>, Condvar)>,
    rx: mpsc::Receiver<(usize, PreviewContent)>,
    handle: Option<JoinHandle<()>>,
}

impl AsyncPreviewWorker {
    fn spawn(loader: Box<dyn Fn(usize) -> PreviewContent + Send + 'static>) -> Self {
        let slot = Arc::new((
            Mutex::new(WorkerSlot {
                pending: None,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker_slot = Arc::clone(&slot);
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let (lock, cvar) = &*worker_slot;
            loop {
                let target = {
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    while guard.pending.is_none() && !guard.closed {
                        guard = match cvar.wait(guard) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                    if guard.closed {
                        break;
                    }
                    guard.pending.take()
                };
                if let Some(index) = target {
                    let content = loader(index);
                    if tx.send((index, content)).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            slot,
            rx,
            handle: Some(handle),
        }
    }

    fn request(&self, item_index: usize) {
        let (lock, cvar) = &*self.slot;
        if let Ok(mut guard) = lock.lock() {
            guard.pending = Some(item_index);
            cvar.notify_one();
        }
    }

    fn try_recv_latest(&self) -> Option<(usize, PreviewContent)> {
        let mut latest = None;
        while let Ok(item) = self.rx.try_recv() {
            latest = Some(item);
        }
        latest
    }
}

impl Drop for AsyncPreviewWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.slot;
        if let Ok(mut guard) = lock.lock() {
            guard.closed = true;
            cvar.notify_one();
        }
        // Detach instead of blocking teardown if a slow external command is in flight.
        let _ = self.handle.take();
    }
}

pub struct PreviewController {
    sync_fn: Option<Box<dyn Fn(usize) -> PreviewContent>>,
    worker: Option<AsyncPreviewWorker>,
    cache: HashMap<usize, PreviewContent>,
    current_target: Option<usize>,
    displayed_target: Option<usize>,
    content: PreviewContent,
    in_flight: bool,
}

impl PreviewController {
    pub fn new(provider: PreviewProvider) -> Self {
        let (sync_fn, worker) = match provider {
            PreviewProvider::None => (None, None),
            PreviewProvider::Sync(f) => (Some(f), None),
            PreviewProvider::Async(f) => (None, Some(AsyncPreviewWorker::spawn(f))),
        };
        Self {
            sync_fn,
            worker,
            cache: HashMap::new(),
            current_target: None,
            displayed_target: None,
            content: PreviewContent::default(),
            in_flight: false,
        }
    }

    pub fn has_provider(&self) -> bool {
        self.sync_fn.is_some() || self.worker.is_some()
    }

    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn select(&mut self, item_index: Option<usize>) -> bool {
        if self.current_target == item_index {
            return false;
        }
        self.current_target = item_index;
        let Some(index) = item_index else {
            self.displayed_target = None;
            self.content = PreviewContent::default();
            self.in_flight = false;
            return true;
        };

        if let Some(sync_fn) = self.sync_fn.as_ref() {
            self.content = sync_fn(index);
            self.displayed_target = Some(index);
            self.in_flight = false;
            return true;
        }

        if let Some(cached) = self.cache.get(&index) {
            self.content = cached.clone();
            self.displayed_target = Some(index);
            self.in_flight = false;
            return true;
        }

        if let Some(worker) = self.worker.as_ref() {
            worker.request(index);
            self.in_flight = true;
            return true;
        }
        false
    }

    /// Poll completed async preview responses. Returns `true` if displayed content changed.
    pub fn poll_ready(&mut self) -> bool {
        let Some(worker) = self.worker.as_ref() else {
            return false;
        };
        let mut changed = false;
        while let Some((index, content)) = worker.try_recv_latest() {
            if self.cache.len() > 256 {
                self.cache.clear();
            }
            self.cache.insert(index, content.clone());
            if self.current_target == Some(index) {
                self.content = content;
                self.displayed_target = Some(index);
                self.in_flight = false;
                changed = true;
            }
        }
        changed
    }

    pub fn content(&self) -> &PreviewContent {
        &self.content
    }
}
