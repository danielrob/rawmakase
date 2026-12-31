//! Photos opened while RAWmakase is already running go to the copy that runs,
//! rather than to a second window on the same catalog.
//!
//! The copy that runs holds `running.lock` in a folder of its own ([`folder`]).
//! A launch with photos that finds the lock taken leaves a request there, `*.json`
//! with the paths. The running copy's window accepts it by renaming it `*.taken`,
//! and the launch ends. Only the window does ([`Listener::accept`]): while it is
//! still starting, hung or quitting nothing accepts, and the launch withdraws its
//! request and opens the photos itself.
//!
//! Files rather than a socket: nothing listens on the network, and only the user
//! can write to the folder.
use sha2::Digest;
use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime};

/// Wakes the window from another thread.
type Wake = Arc<dyn Fn() + Send + Sync>;

/// The waits of the hand-over, which tests shorten.
#[derive(Clone, Copy)]
struct Waits {
    /// How long a launch waits for the running window to accept its request, which
    /// it can't while it is still opening.
    answer: Duration,
    /// Photos sent this close together open together: Windows Explorer starts the
    /// app once for each of the files selected.
    batch_gap: Duration,
    /// How long photos that keep coming are gathered before they open.
    batch_limit: Duration,
}

const WAITS: Waits = Waits {
    answer: Duration::from_secs(10),
    batch_gap: Duration::from_millis(300),
    batch_limit: Duration::from_secs(2),
};

/// How often the folder is looked at without an event, which the system may stop
/// sending.
const RESCAN: Duration = Duration::from_secs(3);
/// No command line is this long, on any system.
const REQUEST_LIMIT: u64 = 64 * 1024 * 1024;
/// What a launch that was killed left behind is removed after this, far longer
/// than any launch waits.
const STALE: Duration = Duration::from_secs(60 * 60);

/// Where the copies of this user's RAWmakase meet: on this computer, never in a
/// synced folder, and apart for each data folder. `None` when it can't be told or
/// other users could write there; then each launch opens a window.
pub(crate) fn folder() -> Option<PathBuf> {
    let data = rawmakase_protocol::paths::data_dir();
    // One name for the folder, however it was given.
    std::fs::create_dir_all(&data).ok()?;
    let data = data.canonicalize().ok()?;
    let name = sha2::Sha256::digest(data.as_os_str().as_encoded_bytes());
    let name: String = name[..8].iter().map(|byte| format!("{byte:02x}")).collect();
    let folder = rawmakase_protocol::paths::local_data_dir()
        .join("running")
        .join(name);
    make_private(&folder).then_some(folder)
}

/// Creates `folder` for this user alone. Returns false when it can't, or when other
/// users can already reach it.
fn make_private(folder: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder);
        made.is_ok()
            && std::fs::symlink_metadata(folder).is_ok_and(|m| {
                m.is_dir()
                    && m.uid() == rustix::process::geteuid().as_raw()
                    && m.mode() & 0o077 == 0
            })
    }
    // The user's own AppData.
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(folder).is_ok()
    }
}

/// What a launch is to do.
pub(crate) enum Launch {
    /// The running copy has the photos: end.
    Sent,
    /// Open a window, listening for later launches.
    Open(Listener),
}

/// Joins the copy running in `folder`: hands it `paths`, when there are some to
/// hand over and it accepts them, or becomes a copy that listens.
pub(crate) fn launch(folder: &Path, paths: &[PathBuf]) -> Launch {
    launch_with(folder, paths, WAITS)
}

fn launch_with(folder: &Path, paths: &[PathBuf], waits: Waits) -> Launch {
    let mut held = lock(folder);
    // A catalog opens in a window of its own, as it always has.
    let catalog = |path: &PathBuf| {
        path.extension()
            .is_some_and(|e| e == "rawmakase" || e == "lrcat")
    };
    if held.is_none()
        && !paths.is_empty()
        && !paths.iter().any(catalog)
        && let Some(request) = leave_request(folder, paths)
    {
        let until = Instant::now() + waits.answer;
        // Until it is accepted, the time is up or the running copy quit.
        while !accepted(&request) && held.is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            held = lock(folder);
        }
        if !withdraw(&request) {
            return Launch::Sent;
        }
    }
    // The first of the launches an Explorer selection makes has its photos open with
    // the others', which are on their way. With another copy running, as when that
    // one is hung, they open in this window alone.
    let first = held.is_some() && !paths.is_empty();
    let own = first && paths.iter().all(|path| crate::storage::is_photo(path));
    let own = own.then(|| Request {
        file: None,
        photos: true,
        paths: paths.to_vec(),
    });
    Launch::Open(Listener::start(folder, held, own, waits))
}

/// Whether the running copy has accepted `request`.
fn accepted(request: &Path) -> bool {
    request.with_extension("taken").exists()
}

/// Takes `request` back; false when the running copy has accepted it.
fn withdraw(request: &Path) -> bool {
    for _ in 0..50 {
        if accepted(request) {
            let _ = std::fs::remove_file(request.with_extension("taken"));
            return false;
        }
        match std::fs::remove_file(request) {
            Ok(()) => return true,
            // Accepted just now, which the next look finds, or lost.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !accepted(request) => return true,
            // Being read, on Windows.
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    // Opened twice rather than not at all.
    true
}

fn lock_file(folder: &Path) -> Option<File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join("running.lock"))
        .ok()
}

/// The lock of the copy that listens, when no copy holds it.
fn lock(folder: &Path) -> Option<File> {
    let file = lock_file(folder)?;
    file.try_lock().ok()?;
    Some(file)
}

/// Whether `paths` are photos alone, by their names. Without any photo the running
/// window would ask the disk whether they are folders, and hang with a network drive
/// that hangs. So this launch asks first: `None` when no answer comes within a
/// second, and it opens them itself.
fn photos_alone(paths: &[PathBuf]) -> Option<bool> {
    // `open_paths` asks the disk nothing when there is any photo.
    if paths.iter().any(|path| crate::storage::is_photo(path)) {
        return Some(paths.iter().all(|path| crate::storage::is_photo(path)));
    }
    let (tell, told) = mpsc::channel();
    let paths = paths.to_vec();
    // Detached: a drive that hangs ends with the process.
    std::thread::Builder::new()
        .name("ask-for-folders".into())
        .spawn(move || {
            // Every path is asked about: any may hang.
            for path in paths {
                let _ = path.is_dir();
            }
            let _ = tell.send(());
        })
        .ok()?;
    told.recv_timeout(Duration::from_secs(1)).ok()?;
    Some(false)
}

/// Leaves a request to open `paths`; `None` when it can't be written down, or the
/// running window shouldn't have it.
fn leave_request(folder: &Path, paths: &[PathBuf]) -> Option<PathBuf> {
    let photos = photos_alone(paths)?;
    // The running copy has another working directory. As `OsString`s, which keep
    // names that aren't Unicode.
    let paths: Vec<OsString> = paths
        .iter()
        .map(|path| std::path::absolute(path).map(PathBuf::into_os_string))
        .collect::<Result<_, _>>()
        .ok()?;
    let text = serde_json::to_vec(&(photos, paths)).ok()?;
    // Named in the order they were left, each apart from every other.
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let request = folder.join(format!("{now:030}-{}-{count}.json", std::process::id()));
    // Whole when it appears under its name.
    let part = request.with_extension("part");
    super::let_running_copy_come_forward();
    std::fs::write(&part, text)
        .and_then(|()| std::fs::rename(&part, &request))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })
        .ok()?;
    Some(request)
}

/// A request found in the folder, not accepted yet.
#[derive(Clone)]
struct Request {
    /// Where it was left; none for what this copy was launched with.
    file: Option<PathBuf>,
    /// Photo files alone, which open together with others.
    photos: bool,
    paths: Vec<PathBuf>,
}

/// The requests in `folder` that `seen` doesn't have, oldest first, and adds them
/// to it. Removes what killed launches left.
fn find_requests(folder: &Path, seen: &mut HashSet<PathBuf>) -> Vec<Request> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let is = |path: &Path, kind: &str| path.extension().is_some_and(|e| e == kind);
    let (mut requests, mut old) = (Vec::new(), Vec::new());
    for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
        let stale = || {
            std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE))
        };
        if is(&path, "json") && !stale() {
            requests.push(path);
        } else if (is(&path, "json") || is(&path, "part") || is(&path, "taken")) && stale() {
            old.push(path);
        }
    }
    for path in old {
        let _ = std::fs::remove_file(path);
    }
    requests.sort();
    seen.retain(|path| requests.contains(path));
    requests
        .into_iter()
        .filter(|path| !seen.contains(path))
        .collect::<Vec<_>>()
        .into_iter()
        .filter_map(|file| {
            let mut text = Vec::new();
            let limit = REQUEST_LIMIT + 1;
            let read = File::open(&file).and_then(|f| f.take(limit).read_to_end(&mut text));
            if read.ok()? as u64 > REQUEST_LIMIT {
                return None;
            }
            seen.insert(file.clone());
            let (photos, paths): (bool, Vec<OsString>) = serde_json::from_slice(&text).ok()?;
            Some(Request {
                file: Some(file),
                photos,
                paths: paths.into_iter().map(PathBuf::from).collect(),
            })
        })
        .collect()
}

#[derive(Default)]
struct Shared {
    /// What was found, those sent together as one, for the window to accept.
    found: Mutex<Vec<Vec<Request>>>,
    /// Accepted, each to open by itself.
    accepted: Mutex<VecDeque<Vec<PathBuf>>>,
    wake: Mutex<Option<Wake>>,
    /// Holding the lock, and so the copy later launches send to.
    listening: AtomicBool,
    /// Something found is still being gathered with what may follow it.
    gathering: AtomicBool,
    /// The window has accepted once, being open.
    opened: AtomicBool,
    stop: AtomicBool,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn wake(&self) {
        let wake = locked(&self.wake).clone();
        if let Some(wake) = wake {
            wake();
        }
    }
}

/// Finds what later launches send, on a thread of its own that ends with
/// [`Self::stop`], for the window to accept and open.
pub(crate) struct Listener {
    shared: Arc<Shared>,
    /// Ends the thread's wait.
    events: mpsc::Sender<()>,
    opens_launch: bool,
    /// When the window first asked for what was still being gathered.
    asked: OnceLock<Instant>,
    batch_limit: Duration,
}

impl Listener {
    /// Listens in `folder` holding `lock`, or once the copy that holds it quits.
    /// `own` is what this copy was launched with, to open with what is sent.
    fn start(folder: &Path, lock: Option<File>, own: Option<Request>, waits: Waits) -> Self {
        let shared = Arc::new(Shared::default());
        let opens_launch = own.is_some();
        shared.gathering.store(opens_launch, Ordering::Release);
        let (events, changed) = mpsc::channel();
        // Detached: with another copy running it waits for that one to quit,
        // however long that takes. Without the thread a later launch opens a
        // window of its own.
        let thread = std::thread::Builder::new()
            .name("later-launches".into())
            .spawn({
                let (shared, events, folder) =
                    (shared.clone(), events.clone(), folder.to_path_buf());
                let own = own.clone();
                move || listen(&folder, lock, own, waits, &shared, events, &changed)
            });
        if thread.is_err() {
            locked(&shared.found).extend(own.map(|own| vec![own]));
            shared.gathering.store(false, Ordering::Release);
        }
        Self {
            shared,
            events,
            opens_launch,
            asked: OnceLock::new(),
            batch_limit: waits.batch_limit,
        }
    }
    /// Whether the photos this copy was launched with come from [`Self::take`].
    pub(crate) fn opens_launch(&self) -> bool {
        self.opens_launch
    }
    /// Calls `wake` when requests arrive, once there is a window to wake.
    pub(crate) fn wake_with(&self, wake: Wake) {
        *locked(&self.shared.wake) = Some(wake);
    }
    /// Accepts the requests found, for [`Self::take`]: from here on the window is
    /// to open them. Call it from the window's own thread, and not while quitting.
    /// Whether a later launch sent any, for which the window comes to the front.
    pub(crate) fn accept(&self) -> bool {
        if self.shared.stop.load(Ordering::Relaxed) {
            return false;
        }
        // The photos this copy was launched with open with what came while its window
        // was opening. The first time, that waits for what is still being gathered,
        // which wakes the window, but no longer than one batch may take.
        let first = self.opens_launch && !self.shared.opened.load(Ordering::Relaxed);
        if first && self.shared.gathering.load(Ordering::Acquire) {
            let asked = *self.asked.get_or_init(Instant::now);
            if asked.elapsed() < self.batch_limit {
                return false;
            }
        }
        let mut found = std::mem::take(&mut *locked(&self.shared.found));
        if first && !found.is_empty() {
            self.shared.opened.store(true, Ordering::Relaxed);
            found = vec![found.into_iter().flatten().collect()];
        }
        let mut any = false;
        for batch in found {
            // Photos selected together open together. A folder is added to the
            // Library, which photos beside it would prevent.
            let mut photos = Vec::new();
            let mut again = Vec::new();
            for request in batch {
                let taken = request
                    .file
                    .as_ref()
                    .map_or(Ok(()), |f| std::fs::rename(f, f.with_extension("taken")));
                match taken {
                    Ok(()) => {}
                    // Withdrawn meanwhile.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    // Being read, on Windows: at the next look.
                    Err(_) => {
                        again.push(request);
                        continue;
                    }
                }
                any |= request.file.is_some();
                if request.photos {
                    photos.extend(request.paths);
                } else {
                    locked(&self.shared.accepted).push_back(request.paths);
                }
            }
            if !again.is_empty() {
                locked(&self.shared.found).push(again);
            }
            if !photos.is_empty() {
                locked(&self.shared.accepted).push_back(photos);
            }
        }
        any
    }
    /// The files accepted first and not taken yet, if any. While more wait, wakes
    /// the window to come back for them.
    pub(crate) fn take(&self) -> Vec<PathBuf> {
        let (files, more) = {
            let mut accepted = locked(&self.shared.accepted);
            (
                accepted.pop_front().unwrap_or_default(),
                !accepted.is_empty(),
            )
        };
        if more {
            self.shared.wake();
        }
        files
    }
    /// Whether accepted files wait to be taken.
    pub(crate) fn waiting(&self) -> bool {
        !locked(&self.shared.accepted).is_empty()
    }
    /// Accepts no more and lets go of the lock: a launch from now on opens a
    /// window of its own.
    pub(crate) fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let _ = self.events.send(());
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop();
    }
}

fn listen(
    folder: &Path,
    lock: Option<File>,
    own: Option<Request>,
    waits: Waits,
    shared: &Shared,
    events: mpsc::Sender<()>,
    changed: &mpsc::Receiver<()>,
) {
    use notify::Watcher;
    let Some(_lock) = lock.or_else(|| {
        let file = lock_file(folder)?;
        file.lock().ok()?;
        Some(file)
    }) else {
        return;
    };
    shared.listening.store(true, Ordering::Relaxed);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // Looking at the folder is an access too, on Linux.
        if !event.is_ok_and(|event| event.kind.is_access()) {
            let _ = events.send(());
        }
    })
    .ok();
    if let Some(watcher) = &mut watcher {
        let _ = watcher.watch(folder, notify::RecursiveMode::NonRecursive);
    }
    let mut seen = HashSet::new();
    let mut together: Vec<Request> = Vec::from_iter(own);
    let mut since = Instant::now();
    // The first look is for what was left before the watch began.
    while !shared.stop.load(Ordering::Relaxed) {
        let more = find_requests(folder, &mut seen);
        if together.is_empty() {
            since = Instant::now();
        }
        let done = (more.is_empty() && since.elapsed() >= waits.batch_gap)
            || since.elapsed() > waits.batch_limit;
        together.extend(more);
        let publish = done && !together.is_empty();
        if publish {
            locked(&shared.found).push(std::mem::take(&mut together));
        }
        shared
            .gathering
            .store(!together.is_empty(), Ordering::Release);
        if !together.is_empty() {
            // More may come, unless the window is closing.
            let until = Instant::now() + waits.batch_gap;
            loop {
                let left = until.saturating_duration_since(Instant::now());
                if changed.recv_timeout(left).is_err() || shared.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            // A window that put off its first photos for these looks at its deadline.
            if !locked(&shared.found).is_empty() {
                shared.wake();
            }
            continue;
        }
        // Again at each look, should the window have been quitting and stayed.
        if publish || !locked(&shared.found).is_empty() {
            shared.wake();
        }
        let _ = changed.recv_timeout(RESCAN);
        while changed.try_recv().is_ok() {}
    }
}

/// Launches with `files` as a later launch does, while `running` accepts them.
#[cfg(test)]
pub(crate) fn send_for_test(folder: &Path, running: &Listener, files: &[PathBuf]) {
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| matches!(launch(folder, files), Launch::Sent));
        while !sent.is_finished() {
            running.accept();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(sent.join().unwrap(), "the running copy accepted nothing");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Waits = Waits {
        answer: Duration::from_secs(10),
        batch_gap: Duration::from_millis(30),
        batch_limit: Duration::from_millis(200),
    };
    fn meeting() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }
    fn opened(launch: Launch) -> Listener {
        match launch {
            Launch::Open(listener) => listener,
            Launch::Sent => panic!("sent to another copy"),
        }
    }
    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < until, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn photo(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }
    fn left(folder: &Path) -> usize {
        let entries = std::fs::read_dir(folder).unwrap();
        entries
            .filter(|e| e.as_ref().unwrap().file_name() != "running.lock")
            .count()
    }

    /// Later launches hand their photos to the copy that runs and end, each
    /// opening apart, and leave nothing behind.
    #[test]
    fn the_running_copy_gets_what_later_launches_open() {
        let dir = meeting();
        let running = opened(launch_with(dir.path(), &[], QUICK));
        let (woken, wakes) = mpsc::channel();
        running.wake_with(Arc::new(move || {
            let _ = woken.send(());
        }));
        let first = [photo("caf\u{e9} 1.ORF"), photo("two.jpg")];
        send_for_test(dir.path(), &running, &first);
        wakes.recv_timeout(Duration::from_secs(5)).unwrap();
        send_for_test(dir.path(), &running, &[photo("three.ARW")]);
        assert_eq!(running.take(), first);
        assert_eq!(running.take(), [photo("three.ARW")]);
        assert!(running.take().is_empty());
        assert_eq!(left(dir.path()), 0);
    }

    /// A name that isn't Unicode arrives as it is.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_unicode_arrives_as_it_is() {
        use std::os::unix::ffi::OsStringExt;
        let dir = meeting();
        let running = opened(launch_with(dir.path(), &[], QUICK));
        let odd = PathBuf::from(OsString::from_vec(b"/photos/\xff.ARW".to_vec()));
        send_for_test(dir.path(), &running, std::slice::from_ref(&odd));
        assert_eq!(running.take(), [odd]);
    }

    /// As Explorer opens a selection, one launch for each file: they open
    /// together. A folder sent with them stays apart, or it would be left out.
    #[test]
    fn photos_sent_together_open_together_and_folders_apart() {
        let dir = meeting();
        let shoot = tempfile::tempdir().unwrap();
        let folder = shoot.path().to_path_buf();
        for paths in [
            vec![photo("a.ARW")],
            vec![folder.clone()],
            vec![photo("b.ARW")],
        ] {
            leave_request(dir.path(), &paths).unwrap();
        }
        let running = opened(launch_with(dir.path(), &[], QUICK));
        wait_for("nothing arrived", || running.accept());
        assert_eq!(running.take(), [folder]);
        assert_eq!(running.take(), [photo("a.ARW"), photo("b.ARW")]);
        assert!(running.take().is_empty());
    }

    /// Photos that keep coming don't keep the first from opening.
    #[test]
    fn photos_that_keep_coming_open_meanwhile() {
        let dir = meeting();
        let running = opened(launch_with(dir.path(), &[], QUICK));
        let until = Instant::now() + Duration::from_secs(20);
        while !running.accept() {
            assert!(Instant::now() < until, "nothing arrived while more came");
            leave_request(dir.path(), &[photo("a.ARW")]).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!running.take().is_empty());
    }

    /// As Explorer opens a selection while no copy runs: whichever launch comes first
    /// opens the window, with its own photo and the others'.
    #[test]
    fn a_selection_opens_together_when_no_copy_runs() {
        let dir = meeting();
        let names = ["a.ARW", "b.ARW", "c.ARW", "d.ARW"];
        std::thread::scope(|scope| {
            let launches = names.map(|name| {
                let folder = dir.path();
                scope.spawn(move || match launch_with(folder, &[photo(name)], QUICK) {
                    Launch::Sent => None,
                    Launch::Open(window) => {
                        assert!(window.opens_launch());
                        // The window opens once the others have sent theirs.
                        wait_for("the others never came", || {
                            locked(&window.shared.found).iter().flatten().count() == names.len()
                        });
                        wait_for("its own photo never came", || {
                            window.accept();
                            window.waiting()
                        });
                        let files = window.take();
                        assert!(window.take().is_empty(), "opened apart");
                        Some(files)
                    }
                })
            });
            let opened: Vec<_> = launches
                .into_iter()
                .filter_map(|launch| launch.join().unwrap())
                .collect();
            assert_eq!(opened.len(), 1, "one window");
            let mut files = opened.concat();
            files.sort();
            assert_eq!(files, names.map(photo));
        });
    }

    /// A listener without its thread, to set what the thread would.
    fn alone(opens_launch: bool, batch_limit: Duration) -> Listener {
        Listener {
            shared: Arc::default(),
            events: mpsc::channel().0,
            opens_launch,
            asked: OnceLock::new(),
            batch_limit,
        }
    }
    fn batch(name: &str) -> Vec<Request> {
        vec![Request {
            file: None,
            photos: true,
            paths: vec![photo(name)],
        }]
    }

    /// A window that opens while photos are still being gathered waits for them, and
    /// opens them with the photos it was launched with.
    #[test]
    fn the_first_photos_wait_for_those_being_gathered() {
        let window = alone(true, Duration::from_secs(60));
        locked(&window.shared.found).push(batch("a.ARW"));
        window.shared.gathering.store(true, Ordering::Release);
        window.accept();
        assert!(!window.waiting(), "opened before the rest came");
        locked(&window.shared.found).push(batch("b.ARW"));
        window.shared.gathering.store(false, Ordering::Release);
        window.accept();
        assert_eq!(window.take(), [photo("a.ARW"), photo("b.ARW")]);
    }

    /// Photos that keep coming don't hold the first back for longer than a batch.
    #[test]
    fn the_first_photos_do_not_wait_for_ever() {
        let window = alone(true, Duration::ZERO);
        locked(&window.shared.found).push(batch("a.ARW"));
        window.shared.gathering.store(true, Ordering::Release);
        window.accept();
        assert_eq!(window.take(), [photo("a.ARW")]);
    }

    /// A window that put off its first photos is woken while more keep coming, so it
    /// opens them once it has waited long enough.
    #[test]
    fn a_window_is_woken_while_more_photos_come() {
        let dir = meeting();
        let waits = Waits {
            batch_limit: Duration::from_secs(60),
            ..QUICK
        };
        let window = opened(launch_with(dir.path(), &[photo("a.ARW")], waits));
        wait_for("its own photo never came", || {
            !locked(&window.shared.found).is_empty()
        });
        let (woken, wakes) = mpsc::channel();
        window.wake_with(Arc::new(move || {
            let _ = woken.send(());
        }));
        let until = Instant::now() + Duration::from_secs(20);
        // Each comes before the last is gathered, so nothing more is published.
        while !(window.shared.gathering.load(Ordering::Acquire) && wakes.try_recv().is_ok()) {
            assert!(Instant::now() < until, "never woken while gathering");
            leave_request(dir.path(), &[photo("b.ARW")]).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A window launched without photos opens what is sent apart, apart, also when it
    /// could not accept for a while, as while it asked whether to quit.
    #[test]
    fn a_window_launched_without_photos_joins_nothing() {
        let window = alone(false, Duration::from_secs(60));
        locked(&window.shared.found).extend([batch("a.ARW"), batch("b.ARW")]);
        window.shared.gathering.store(true, Ordering::Release);
        window.accept();
        assert_eq!(window.take(), [photo("a.ARW")]);
        assert_eq!(window.take(), [photo("b.ARW")]);
    }

    /// A launch that got no answer opens its photos in its own window, not from a
    /// queue that waits for the hung copy to end.
    #[test]
    fn a_launch_without_an_answer_opens_its_photos_itself() {
        let dir = meeting();
        let _hung = lock(dir.path()).unwrap();
        let unanswered = Waits {
            answer: Duration::from_millis(100),
            ..QUICK
        };
        let window = opened(launch_with(dir.path(), &[photo("a.ARW")], unanswered));
        assert!(!window.opens_launch());
    }

    /// A launch without photos, or with a catalog, opens a window as before, and
    /// takes over listening once the first copy quits.
    #[test]
    fn a_second_window_listens_once_the_first_quits() {
        let dir = meeting();
        let first = opened(launch_with(dir.path(), &[], QUICK));
        let second = opened(launch(dir.path(), &[photo("Other.rawmakase")]));
        let listens = |copy: &Listener| copy.shared.listening.load(Ordering::Relaxed);
        wait_for("the first never listened", || listens(&first));
        assert!(!listens(&second));
        drop(first);
        wait_for("the second never listened", || listens(&second));
        send_for_test(dir.path(), &second, &[photo("a.ARW")]);
        assert_eq!(second.take(), [photo("a.ARW")]);
    }

    /// A window that accepts nothing, being hung or asked to quit, doesn't keep
    /// the photos: the launch opens them itself, and the window can't later.
    #[test]
    fn a_window_that_accepts_nothing_is_not_waited_for() {
        let dir = meeting();
        let hung = opened(launch_with(dir.path(), &[], QUICK));
        let unanswered = Waits {
            answer: Duration::from_millis(300),
            ..QUICK
        };
        let _window = opened(launch_with(dir.path(), &[photo("a.ARW")], unanswered));
        assert_eq!(left(dir.path()), 0);
        assert!(!hung.accept());
        assert!(hung.take().is_empty());
    }

    /// A launch whose request the running copy found but quit without accepting
    /// opens the photos itself, without waiting out its time.
    #[test]
    fn a_copy_that_quits_leaves_the_photos_to_the_launch() {
        let dir = meeting();
        let quitting = opened(launch_with(dir.path(), &[], QUICK));
        std::thread::scope(|scope| {
            let later = scope.spawn(|| opened(launch(dir.path(), &[photo("a.ARW")])));
            wait_for("the request was never found", || {
                !locked(&quitting.shared.found).is_empty()
            });
            quitting.stop();
            assert!(!quitting.accept());
            let later = later.join().unwrap();
            wait_for("the launch never listened", || {
                later.shared.listening.load(Ordering::Relaxed)
            });
        });
        assert_eq!(left(dir.path()), 0);
    }

    /// Another user's folder, or one others can write to, is not used.
    #[cfg(unix)]
    #[test]
    fn a_folder_others_can_write_to_is_not_used() {
        use std::os::unix::fs::PermissionsExt;
        let dir = meeting();
        let folder = dir.path().join("running/1");
        assert!(make_private(&folder));
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(!make_private(&folder));
    }
}
