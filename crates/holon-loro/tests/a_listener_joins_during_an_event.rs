//! A worker that starts to listen while another thread's write is being
//! delivered joins at once, and hears each later write once.
//!
//! One fixed order, not a drawn one: our copy of the library draws threads,
//! listeners and drops (`loro-internal/tests/listener_during_event.rs`). This
//! test holds Holon to a library version that has the rule.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

use holon_loro::LoroDocument;

/// How often the second listener was called after the write it joined in, and
/// after the next one.
fn calls_of_a_listener_that_joins_during_a_write() -> (usize, usize) {
    let document = Arc::new(LoroDocument::new("listener-joins".to_string()).unwrap());
    let (event_started, wait_for_event) = channel();
    let (joined, wait_for_join) = channel();
    let wait_for_join = Mutex::new(Some(wait_for_join));
    let _first = document.doc().subscribe_root(Arc::new(move |_| {
        if let Some(wait_for_join) = wait_for_join.lock().unwrap().take() {
            event_started.send(()).unwrap();
            wait_for_join.recv().unwrap();
        }
    }));

    let calls = Arc::new(Mutex::new(0));
    let joiner = thread::spawn({
        let (document, calls) = (document.clone(), calls.clone());
        move || {
            wait_for_event.recv().unwrap();
            let second = document
                .doc()
                .subscribe_root(Arc::new(move |_| *calls.lock().unwrap() += 1));
            joined.send(()).unwrap();
            second
        }
    });

    document.insert_text("text", 0, "a").unwrap();
    let _second = joiner.join().unwrap();
    let during = *calls.lock().unwrap();
    document.insert_text("text", 1, "b").unwrap();
    let after = *calls.lock().unwrap();
    (during, after)
}

#[test]
fn a_listener_that_joins_during_an_event_hears_each_later_write_once() {
    // On a thread of its own: a listener that cannot join can hold its writer
    // for ever, and that must fail the test, not hang it.
    let (done, wait_for_done) = channel();
    thread::spawn(move || done.send(calls_of_a_listener_that_joins_during_a_write()));
    let calls = wait_for_done
        .recv_timeout(Duration::from_secs(30))
        .expect("a listener that joins during an event must not stop the writer");
    assert_eq!(calls, (0, 1));
}
