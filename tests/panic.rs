//! What a panic does on the main thread and on any other one. The hook is the
//! whole process's, so this file has one test.

use std::panic::{self, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::{fs, path::Path};

use mcyenc::log::Log;
use mcyenc::ui::drive::panic_hook;

fn logged(dir: &Path) -> Vec<String> {
    let text = fs::read_to_string(dir.join("mcyenc.log")).expect("the log");
    let after_time = |line: &str| line.split_once(' ').expect("a time").1.to_owned();
    text.lines().map(after_time).collect()
}

#[test]
fn only_the_main_thread_shows_its_panic() {
    let dir = tempfile::tempdir().expect("a folder");
    let log = Log::open(dir.path()).expect("a log");
    let shown = Arc::new(AtomicUsize::new(0));
    let count = shown.clone();
    let show = move |_: &panic::PanicHookInfo<'_>| {
        count.fetch_add(1, Ordering::Relaxed);
    };
    let main = thread::current().id();
    let before = panic::take_hook();
    panic::set_hook(panic_hook(main, log, Box::new(show)));

    let other = thread::spawn(|| panic!("on another\nthread")).join();
    let (shown_then, logged_then) = (shown.load(Ordering::Relaxed), logged(dir.path()));
    let main = catch_unwind(|| panic!("on the main thread"));
    let (shown_now, logged_now) = (shown.load(Ordering::Relaxed), logged(dir.path()));

    // From here on a failure of this test is printed.
    panic::set_hook(before);
    assert!(other.is_err() && main.is_err());
    assert_eq!(shown_then, 0);
    assert_eq!(logged_then.len(), 1, "{logged_then:?}");
    let line = &logged_then[0];
    assert!(line.starts_with("panic: panicked at "), "{line}");
    assert!(line.contains("panic.rs:"), "{line}");
    assert!(line.ends_with(" on another thread"), "{line}");
    assert_eq!(shown_now, 1);
    assert_eq!(logged_now, logged_then);
}
