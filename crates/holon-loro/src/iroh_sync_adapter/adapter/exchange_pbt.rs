//! One exchange of two documents over a drawn link, in virtual time: each
//! document ends as it was or with the whole update of the other side.

use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Poll;

use loro::LoroText;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::io::DuplexStream;
use tokio::io::ReadBuf;

use super::*;

const PART: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    ToInitiator,
    ToAcceptor,
}

#[derive(Clone, Copy, Debug)]
enum Link {
    Whole,
    /// Holds each way for five seconds after every part.
    Slow,
    /// Both ways end when a byte after the first `after` bytes of `way` comes.
    Cut {
        way: Way,
        after: usize,
    },
    /// `way` passes `after` bytes and then nothing, not even its end.
    Stands {
        way: Way,
        after: usize,
    },
}

#[derive(Clone, Copy, Debug)]
struct Case {
    initiator_chars: usize,
    acceptor_chars: usize,
    link: Link,
}

/// One end of a way. A way that its writer did not finish, or that the link
/// cut, ends for its reader with a reset, as on a QUIC connection.
struct End {
    pipe: DuplexStream,
    finished: Arc<AtomicBool>,
    cut: Arc<AtomicBool>,
}

impl AsyncRead for End {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut self.pipe).poll_read(cx, buf))?;
        let clean = self.finished.load(Ordering::SeqCst) && !self.cut.load(Ordering::SeqCst);
        if buf.filled().len() == before && !clean {
            return Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for End {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.finished.store(true, Ordering::SeqCst);
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

/// Carry one way until its writer ends. `Err` when the link is cut.
/// `disturbed` tells that the link kept bytes back.
async fn carry(
    mut from: DuplexStream,
    mut to: DuplexStream,
    link: Link,
    way: Way,
    disturbed: &AtomicBool,
) -> Result<(), ()> {
    let mut buf = vec![0; 64 * 1024];
    let mut passed = 0;
    let stop = match link {
        Link::Cut { way: w, after } | Link::Stands { way: w, after } if w == way => after,
        _ => usize::MAX,
    };
    loop {
        let to_hold = match link {
            Link::Slow => PART - passed % PART,
            _ => buf.len(),
        };
        let room = to_hold.min(buf.len()).min((stop - passed).max(1));
        let Ok(n @ 1..) = from.read(&mut buf[..room]).await else {
            return Ok(());
        };
        if passed == stop {
            disturbed.store(true, Ordering::SeqCst);
            match link {
                Link::Cut { .. } => return Err(()),
                _ => std::future::pending().await,
            }
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return Ok(());
        }
        passed += n;
        if matches!(link, Link::Slow) && passed % PART == 0 {
            sleep(Duration::from_secs(5)).await;
        }
    }
}

struct Round {
    initiator: Result<()>,
    acceptor: Result<()>,
    /// The link cut or stopped the exchange.
    disturbed: bool,
}

async fn round(initiator: &Arc<LoroDoc>, acceptor: &Arc<LoroDoc>, link: Link) -> Round {
    let cut = Arc::new(AtomicBool::new(false));
    let disturbed = AtomicBool::new(false);
    let way = || {
        let (near, link_in) = tokio::io::duplex(64 * 1024);
        let (link_out, far) = tokio::io::duplex(64 * 1024);
        let finished = Arc::new(AtomicBool::new(false));
        let end = |pipe| End {
            pipe,
            finished: finished.clone(),
            cut: cut.clone(),
        };
        (end(near), link_in, link_out, end(far))
    };
    let (mut i_send, up_in, up_out, mut a_recv) = way();
    let (mut a_send, down_in, down_out, mut i_recv) = way();
    let peer = |n| PeerFingerprint::from_bytes([n; 32]);
    let grant = Capabilities::read_write;
    let to_acceptor = AdmittedPeer::dialed("drawn", peer(2), grant());
    let to_initiator = AdmittedPeer::ungated("drawn", peer(1), grant());
    // `move`: each side drops its streams at its end, as it drops its
    // connection.
    let i = async move {
        exchange_as_initiator(&mut i_send, &mut i_recv, initiator, &to_acceptor, None).await
    };
    let a = async move {
        exchange_as_acceptor(&mut a_send, &mut a_recv, acceptor, &to_initiator, None).await
    };
    let relay = async {
        let carried = tokio::try_join!(
            carry(up_in, up_out, link, Way::ToAcceptor, &disturbed),
            carry(down_in, down_out, link, Way::ToInitiator, &disturbed),
        );
        if carried.is_err() {
            cut.store(true, Ordering::SeqCst);
        }
    };
    let ends = async { tokio::join!(i, a) };
    tokio::pin!(ends);
    let (initiator, acceptor) = tokio::select! {
        ended = &mut ends => ended,
        () = relay => ends.await,
    };
    Round {
        initiator,
        acceptor,
        disturbed: disturbed.load(Ordering::SeqCst),
    }
}

/// `chars` letters that do not compress, so an update is about as long.
fn letters(seed: u64, chars: usize) -> String {
    use rand::RngCore;
    use rand::SeedableRng;
    let mut bytes = vec![0u8; chars];
    rand::rngs::StdRng::seed_from_u64(seed).fill_bytes(&mut bytes);
    bytes.iter().map(|b| (b'0' + b % 64) as char).collect()
}

/// The length of one text. Loro's import into a document that is not empty
/// takes time with the square of the length of a text.
const BLOCK: usize = 16 * 1024;

fn doc(peer: u64, chars: usize) -> Arc<LoroDoc> {
    let doc = LoroDoc::new();
    doc.set_peer_id(peer).unwrap();
    let blocks = doc.get_map("blocks");
    for (n, text) in letters(peer, chars).as_bytes().chunks(BLOCK).enumerate() {
        blocks
            .insert_container(&format!("{peer}-{n}"), LoroText::new())
            .unwrap()
            .insert(0, std::str::from_utf8(text).unwrap())
            .unwrap();
    }
    doc.commit();
    Arc::new(doc)
}

fn in_virtual_time<T>(what: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(what)
}

async fn check(case: Case) -> Result<(), String> {
    let (i, a) = (doc(1, case.initiator_chars), doc(2, case.acceptor_chars));
    let before = (i.get_deep_value(), a.get_deep_value());
    let merged = i.fork();
    merged
        .import(&a.export(ExportMode::all_updates()).unwrap())
        .unwrap();
    let merged = merged.get_deep_value();

    let round_limit = Duration::from_secs(1200);
    let got = timeout(round_limit, round(&i, &a, case.link))
        .await
        .map_err(|_| format!("a side still waits after {round_limit:?}"))?;
    let after = (i.get_deep_value(), a.get_deep_value());
    let sides = format!("initiator {:?}, acceptor {:?}", got.initiator, got.acceptor);
    if got.disturbed {
        if got.initiator.is_ok() || got.acceptor.is_ok() {
            return Err(format!("a side calls a broken exchange complete: {sides}"));
        }
        if (after.0 != before.0 && after.0 != merged) || (after.1 != before.1 && after.1 != merged)
        {
            return Err(format!("a document holds a part of an update: {sides}"));
        }
        let next = round(&i, &a, Link::Whole).await;
        if next.initiator.is_err() || next.acceptor.is_err() {
            return Err("the round after a broken one failed".into());
        }
    } else if got.initiator.is_err() || got.acceptor.is_err() {
        return Err(format!("an exchange that nothing stopped failed: {sides}"));
    }
    if i.get_deep_value() != merged || a.get_deep_value() != merged {
        return Err(format!("the documents are not equal: {sides}"));
    }
    Ok(())
}

fn chars() -> impl Strategy<Value = usize> {
    prop_oneof![
        Just(0),
        Just(1),
        // An update is some hundred bytes longer than its texts.
        (1..=4usize, 0..600usize).prop_map(|(parts, less)| parts * PART - less),
        2..5 * PART,
    ]
}

fn link() -> impl Strategy<Value = Link> {
    let at = || {
        let way = prop_oneof![Just(Way::ToInitiator), Just(Way::ToAcceptor)];
        let after = prop_oneof![
            0..200usize,
            (1..=4usize, 0..600usize).prop_map(|(parts, more)| parts * PART + more),
            0..5 * PART,
        ];
        (way, after)
    };
    prop_oneof![
        1 => Just(Link::Whole),
        1 => Just(Link::Slow),
        3 => at().prop_map(|(way, after)| Link::Cut { way, after }),
        2 => at().prop_map(|(way, after)| Link::Stands { way, after }),
    ]
}

#[test]
fn an_exchange_moves_whole_updates_or_nothing_over_any_link() {
    let several = 3 * PART;
    let fixed = [
        (11 * 1024 * 1024, 11 * 1024 * 1024, Link::Whole),
        (12 * PART, 12 * PART, Link::Slow),
    ];
    let broken = [Way::ToInitiator, Way::ToAcceptor]
        .into_iter()
        .flat_map(|way| {
            [100, PART + 300, 2 * PART + 300]
                .into_iter()
                .flat_map(move |after| [Link::Cut { way, after }, Link::Stands { way, after }])
        })
        .map(|link| (several, several, link));
    let failed: Vec<String> = fixed
        .into_iter()
        .chain(broken)
        .filter_map(|(initiator_chars, acceptor_chars, link)| {
            let case = Case {
                initiator_chars,
                acceptor_chars,
                link,
            };
            in_virtual_time(check(case))
                .err()
                .map(|e| format!("{case:?}: {e}"))
        })
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));

    TestRunner::new(Config {
        cases: 64,
        ..Config::default()
    })
    .run(
        &(chars(), chars(), link()),
        |(initiator_chars, acceptor_chars, link)| {
            in_virtual_time(check(Case {
                initiator_chars,
                acceptor_chars,
                link,
            }))
            .map_err(TestCaseError::fail)
        },
    )
    .unwrap();
}
