//! Files other apps open in RAWmakase on macOS: Finder's Open With, a drop on
//! the Dock icon, `open -a RAWmakase` and photo managers' "edit in". macOS sends
//! them to the running app as an event, never as arguments, and shows "RAWmakase
//! cannot open files in this format" when the app delegate doesn't take them.
//!
//! winit's delegate leaves `application:openURLs:` out, so [`install`] adds it, as
//! [`super::quit`] adds `applicationShouldTerminate:`. The files wait here until
//! the editor takes them, each request apart: at launch they arrive before it exists.
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;

use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSArray, NSDictionary, NSString, NSURL, NSUserDefaults};

thread_local! {
    /// The requests the editor hasn't taken, each with the files opened together.
    /// AppKit and the editor both run on the main thread.
    static OPENED: RefCell<VecDeque<Vec<PathBuf>>> = const { RefCell::new(VecDeque::new()) };
    /// Wakes the editor to take them, once there is one.
    static WAKE: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Takes the files macOS opens from now on. Call it once the event loop is built,
/// which sets winit's delegate, and before it runs: the files the app was
/// launched with arrive as it starts.
pub(crate) fn install() {
    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    // AppKit also sends the command line's paths as files to open. `run` has
    // those already, so they would open twice.
    let key = NSString::from_str("NSTreatUnknownArgumentsAsOpen");
    let value = NSString::from_str("NO");
    let defaults = NSDictionary::<NSString, AnyObject>::from_slices(&[&*key], &[value.as_ref()]);
    // SAFETY: the dictionary maps a string to a string, a property list.
    unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&defaults) };
    if let Some(delegate) = NSApplication::sharedApplication(main_thread).delegate() {
        let delegate: &AnyObject = delegate.as_ref();
        add_open_urls(delegate.class());
    }
}

/// Calls `wake` whenever files arrive.
pub(crate) fn wake_with(wake: impl Fn() + 'static) {
    WAKE.set(Some(Box::new(wake)));
}

/// The files of the oldest request not taken yet, if any. While more wait, wakes
/// the editor to come back for them.
pub(crate) fn take() -> Vec<PathBuf> {
    let (files, more) = OPENED.with_borrow_mut(|opened| {
        let files = opened.pop_front().unwrap_or_default();
        (files, !opened.is_empty())
    });
    if more {
        wake();
    }
    files
}

/// Whether a request waits to be taken.
pub(crate) fn waiting() -> bool {
    OPENED.with_borrow(|opened| !opened.is_empty())
}

fn wake() {
    WAKE.with_borrow(|wake| {
        if let Some(wake) = wake {
            wake();
        }
    });
}

/// Gives `class`, an app delegate's, `application:openURLs:`.
fn add_open_urls(class: &AnyClass) {
    type OpenUrls = extern "C-unwind" fn(&AnyObject, Sel, Option<&NSApplication>, &NSArray<NSURL>);
    let open: OpenUrls = open_urls;
    // SAFETY: the method's types match its encoding ("v@:@@": no reply, the
    // receiver, the selector, the application and the URLs), and the class has no
    // such method to replace.
    unsafe {
        objc2::ffi::class_addMethod(
            (class as *const AnyClass).cast_mut(),
            sel!(application:openURLs:),
            std::mem::transmute::<OpenUrls, Imp>(open),
            c"v@:@@".as_ptr(),
        );
    }
}

/// `application:openURLs:` (see [`install`]).
extern "C-unwind" fn open_urls(
    _delegate: &AnyObject,
    _command: Sel,
    app: Option<&NSApplication>,
    urls: &NSArray<NSURL>,
) {
    let files: Vec<PathBuf> = urls
        .iter()
        .filter(|url| url.isFileURL())
        // Not `to_file_path`, which decomposes accents: the catalog has the name
        // as the disk spells it.
        .filter_map(|url| url.path())
        .map(|path| PathBuf::from(path.to_string()))
        .collect();
    if files.is_empty() {
        return;
    }
    OPENED.with_borrow_mut(|opened| opened.push_back(files));
    // macOS brings the app forward but leaves a minimized window in the Dock,
    // where it draws no frame and the files would wait unseen.
    for window in app.into_iter().flat_map(|app| app.windows()) {
        if window.isMiniaturized() {
            window.deminiaturize(None);
        }
    }
    wake();
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::rc::Retained;
    use objc2::runtime::{ClassBuilder, NSObject};
    use objc2::{ClassType, msg_send};
    use std::cell::Cell;
    use std::rc::Rc;

    /// Requests wait in order and apart, accents as they were, until each is taken
    /// once, and wake the editor when there is one. A web address is not a file.
    #[test]
    fn files_macos_opens_wait_until_the_editor_takes_them() {
        let class = ClassBuilder::new(c"RawmakaseOpenFilesTestDelegate", NSObject::class())
            .expect("the class is made once")
            .register();
        add_open_urls(class);
        // SAFETY: the class is an NSObject with no state of its own.
        let delegate: Retained<NSObject> = unsafe { msg_send![class, new] };
        let send = |urls: &[Retained<NSURL>]| {
            let urls = NSArray::from_retained_slice(urls);
            // SAFETY: the method takes an application, which it may be sent
            // without as here, and an array of URLs.
            unsafe {
                let _: () = msg_send![
                    &*delegate,
                    application: std::ptr::null::<NSApplication>(),
                    openURLs: &*urls
                ];
            }
        };
        let file = |path: &str| NSURL::fileURLWithPath(&NSString::from_str(path));
        let web = NSURL::URLWithString(&NSString::from_str("https://example.com/c.ARW")).unwrap();

        // As macOS sends a file whose name the disk has composed.
        let accented =
            NSURL::URLWithString(&NSString::from_str("file:///photos/caf%C3%A9%201.ORF")).unwrap();

        // At launch, before the editor: two requests, the first of two files.
        send(&[file("/photos/b.ARW"), web, file("/photos/a.ARW")]);
        send(&[accented]);
        let woken = Rc::new(Cell::new(0));
        let count = woken.clone();
        wake_with(move || count.set(count.get() + 1));
        let first = [
            PathBuf::from("/photos/b.ARW"),
            PathBuf::from("/photos/a.ARW"),
        ];
        assert_eq!(take(), first);
        assert_eq!(woken.get(), 1, "another request waits");
        assert_eq!(take(), [PathBuf::from("/photos/caf\u{e9} 1.ORF")]);
        assert!(take().is_empty(), "each file opens once");
        assert_eq!(woken.get(), 1);

        send(&[file("/photos/d.jpg")]);
        assert_eq!(woken.get(), 2);
        assert_eq!(take(), [PathBuf::from("/photos/d.jpg")]);
    }
}
