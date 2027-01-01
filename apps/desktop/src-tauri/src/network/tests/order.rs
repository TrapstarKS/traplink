//! The copy made last wins, whatever arrives first. Several computers with
//! real sessions between them, and one pointer that goes from one to another.
#[cfg(target_os = "linux")]
use super::super::follow::describe;
use super::super::follow::{control_arrived, copy_here, follow, replaced};
use super::*;
use crate::{clipboard::Content, flow::SwitchEvent};

fn text(text: &str) -> Content {
    Content::Text(text.into())
}
async fn copy(core: &Core, content: &str) {
    core.clipboard.write(text(content)).await.unwrap();
}
fn clip(core: &Core) -> String {
    match core.clipboard.peek() {
        Some(Content::Text(text)) => text,
        _ => String::new(),
    }
}
async fn within(limit: Duration, check: impl Fn() -> bool) -> bool {
    tokio::time::timeout(limit, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

/// Computers that trust each other and are linked by real sessions.
struct Lan {
    cores: Vec<Arc<Core>>,
    peers: Vec<Peer>,
    protocol: u32,
    directories: Vec<tempfile::TempDir>,
}
impl Lan {
    async fn new(count: usize) -> Self {
        Self::speaking(crate::link::PROTOCOL, count).await
    }
    async fn speaking(protocol: u32, count: usize) -> Self {
        let (mut cores, mut peers, mut directories) = (Vec::new(), Vec::new(), Vec::new());
        for n in 0..count {
            let (directory, core, peer) = receiving_fixture();
            core.data.lock().unwrap().peers.clear();
            peers.push(Peer {
                name: format!("Computer {n}"),
                ..peer
            });
            cores.push(core);
            directories.push(directory);
        }
        for (n, core) in cores.iter().enumerate() {
            for (m, peer) in peers.iter().enumerate() {
                if n != m {
                    core.data.lock().unwrap().peers.push(TrustedPeer {
                        peer: peer.clone(),
                        public_key: String::new(),
                    });
                }
            }
            allow_clipboard(core);
        }
        let lan = Self {
            cores,
            peers,
            protocol,
            directories,
        };
        for a in 0..count {
            for b in a + 1..count {
                lan.link(a, b).await;
            }
        }
        lan
    }
    async fn link(&self, a: usize, b: usize) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(address), listener.accept());
        let (local, remote) = noise_transport_pair();
        for (at, stream, noise, peer) in [
            (a, client.unwrap(), local, b),
            (b, server.unwrap().0, remote, a),
        ] {
            stream.set_nodelay(true).unwrap();
            install_session(
                self.cores[at].clone(),
                stream,
                noise,
                self.peers[peer].clone(),
                self.protocol,
                false,
            )
            .unwrap();
        }
    }
    /// The pointer of `a` goes to `b`, in the order a confirmed start has.
    fn go(&self, a: usize, b: usize) -> Uuid {
        let (from, id) = (&self.cores[a], &self.peers[b].id);
        let token = self.start(a, b, true);
        let confirmed = SwitchEvent::Started {
            peer: id.clone(),
            ok: true,
        };
        let mut state = from.input.lock().unwrap();
        assert!(state.flow.switch.apply(confirmed));
        drop(state);
        follow_clipboard(from.clone(), id.clone(), Departure::Visit(token));
        token
    }
    /// `b` took in the pointer of `a`, which has not heard of that yet.
    fn start(&self, a: usize, b: usize, clipboard: bool) -> Uuid {
        let (from, to, id) = (&self.cores[a], &self.cores[b], &self.peers[b].id);
        let link = session(from, id).unwrap();
        let config =
            crate::flow::FlowConfig::new(FlowEdge::Right, FlowMode::Edge, 0, true, clipboard);
        let config = config.unwrap();
        let token = {
            let mut state = from.input.lock().unwrap();
            state.flow.peers.insert(id.clone(), config);
            let begun = state
                .flow
                .begin_switch(id, config.edge, Instant::now(), link);
            begun.unwrap()
        };
        let stay = set_off(from, id, token);
        // Elsewhere this would inject real input.
        #[cfg(target_os = "linux")]
        to.input
            .lock()
            .unwrap()
            .host(&self.peers[a].id, token, clipboard);
        control_arrived(to, &self.peers[a].id, Some(token), stay);
        token
    }
    /// The pointer touches the edge and is gone again before `b` confirms.
    #[cfg(target_os = "linux")]
    async fn brush(&self, a: usize, b: usize) {
        let (from, id) = (&self.cores[a], &self.peers[b].id);
        let token = self.start(a, b, true);
        crate::flow::session_ended(&mut from.input.lock().unwrap().flow, id);
        stay_ended(from);
        try_send(from, id, FlowPacket::Stop.into_wire(Some(token)));
        self.nobody_visits(b).await;
    }
    #[cfg(target_os = "linux")]
    async fn nobody_visits(&self, at: usize) {
        let gone = || !self.cores[at].input.lock().unwrap().busy();
        assert!(within(Duration::from_secs(3), gone).await);
    }
    /// The connection drops, and Flow makes a new one.
    async fn lose(&self, a: usize, b: usize) {
        for (at, peer) in [(a, b), (b, a)] {
            drop_session(&self.cores[at], &self.peers[peer].id);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.link(a, b).await;
    }
    /// Visits `b` from `a` and comes back. What each of them has by then.
    async fn both_have(&self, a: usize, b: usize) -> (String, String) {
        let visit = self.go(a, b);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let there = clip(&self.cores[b]);
        self.back(a, b, visit).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        (there, clip(&self.cores[a]))
    }
    /// Back over the edge: `b` sends its return and starts following.
    async fn back(&self, a: usize, b: usize, token: Uuid) {
        let (from, to) = (&self.cores[a], &self.cores[b]);
        #[cfg(target_os = "linux")]
        to.input.lock().unwrap().guest_returns();
        let back = FlowPacket::Return { entry: 0.5 }.into_wire(Some(token));
        try_send(to, &self.peers[a].id, back);
        follow_clipboard(to.clone(), self.peers[a].id.clone(), Departure::Return);
        assert!(
            within(Duration::from_secs(3), || !crate::input::active_with(
                from,
                &self.peers[b].id
            ))
            .await
        );
    }
}

/// The copy before the last one takes longer than the late window to arrive.
#[tokio::test]
async fn a_late_copy_survives_a_slow_delivery_of_the_one_before() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, "copied an hour ago").await;
    control_arrived(&core, &peer.id, None, Some(Stay::of_another(1)));
    // 9.8 of the 10 seconds are gone; the delivery takes the rest and more.
    let left = Instant::now() - Duration::from_millis(9_800);
    let epoch = core.clipboard_follow.pass_on().unwrap();
    tokio::spawn({
        let (core, id) = (core.clone(), peer.id.clone());
        async move { follow(&core, &id, Departure::Return, epoch, left).await }
    });
    let Some(Wire::Clipboard { request, .. }) = remote.next().await else {
        panic!("expected the clipboard text");
    };
    // The slow app fills the clipboard inside the window.
    copy(&core, "the one Ctrl+C").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    remote
        .send(Wire::Ack {
            request,
            error: None,
        })
        .await;
    let next = tokio::time::timeout(Duration::from_secs(2), remote.next()).await;
    assert!(
        matches!(next, Ok(Some(Wire::Clipboard { text, .. })) if text == "the one Ctrl+C"),
        "the last copy never went out"
    );
}

/// X is large and still on its way to B when the user copies Y there, looks
/// at A for a moment and goes back to B.
#[tokio::test]
async fn a_large_older_copy_does_not_replace_a_newer_one_after_a_bounce() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let large = "x".repeat(MAX_CLIPBOARD + 1);
    copy(b, "what b had").await;
    copy(a, &large).await;
    // Stands for the seconds that a large copy needs.
    let transfer = test_hold::hold(&receive_folder(b).unwrap());
    let visit = lan.go(0, 1);
    let id = &lan.peers[0].id;
    assert!(
        within(Duration::from_secs(3), || session(b, id)
            .unwrap()
            .clipboard
            .incoming
            .lock()
            .unwrap()
            .is_some())
        .await
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    copy(b, "y").await;
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let visit = lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    transfer.add_permits(100);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(clip(b), "y", "the older copy replaced the newer one on b");
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(clip(a), "y", "the newer copy never came along to a");
}

/// The same, but the user returns to A while X still travels: Y stays behind.
#[tokio::test]
async fn a_newer_copy_comes_along_after_a_bounce_during_a_large_one() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let large = "x".repeat(MAX_CLIPBOARD + 1);
    copy(b, "what b had").await;
    copy(a, &large).await;
    let transfer = test_hold::hold(&receive_folder(b).unwrap());
    let visit = lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    copy(b, "y").await;
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let visit = lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    lan.back(0, 1, visit).await;
    transfer.add_permits(100);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(clip(b), "y");
    assert_eq!(clip(a), "y", "the newer copy never came along to a");
}

/// X appears late on A, after Y was copied on B, so B keeps Y. Y cannot
/// travel. Going back to B to paste Y must not find X there.
#[tokio::test]
async fn a_copy_that_gave_way_once_gives_way_again() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "before").await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "before").await);
    // Something only b can use, such as a folder.
    b.clipboard
        .offer(vec![Content::Files(vec![folder(&lan, 1)])]);
    let kept = b.clipboard.sequence();
    copy(a, "x, from a slow app").await;
    let id = &lan.peers[1].id;
    assert!(
        within(Duration::from_secs(3), || a
            .clipboard_follow
            .copies()
            .get(id)
            .is_some_and(|copy| copy.state == "kept"))
        .await
    );
    assert_eq!(b.clipboard.sequence(), kept);
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        b.clipboard.sequence(),
        kept,
        "the copy that b had kept away replaced its newer one: {}",
        clip(b)
    );
}
fn folder(lan: &Lan, n: usize) -> PathBuf {
    lan.directories[n].path().to_path_buf()
}

/// C answers Ctrl+C slowly. Until then the user has copied something on B and
/// brought it home.
#[tokio::test]
async fn a_late_copy_from_a_third_computer_does_not_replace_a_newer_one() {
    let lan = Lan::new(3).await;
    let (a, b, c) = (&lan.cores[0], &lan.cores[1], &lan.cores[2]);
    copy(a, "old").await;
    let visit = lan.go(0, 2);
    assert!(within(Duration::from_secs(3), || clip(c) == "old").await);
    // Ctrl+C on c happens here.
    lan.back(0, 2, visit).await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "old").await);
    copy(b, "z, copied last").await;
    lan.back(0, 1, visit).await;
    assert!(within(Duration::from_secs(3), || clip(a) == "z, copied last").await);
    copy(c, "y, copied first").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(clip(a), "z, copied last");
}

/// The same with a copy made on A itself, once another visit has ended.
#[tokio::test]
async fn a_visit_elsewhere_does_not_make_a_late_copy_newer() {
    let lan = Lan::new(3).await;
    let (a, b, c) = (&lan.cores[0], &lan.cores[1], &lan.cores[2]);
    copy(a, "old").await;
    let visit = lan.go(0, 2);
    assert!(within(Duration::from_secs(3), || clip(c) == "old").await);
    // Ctrl+C on c happens here.
    lan.back(0, 2, visit).await;
    copy(a, "x, copied last").await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "x, copied last").await);
    lan.back(0, 1, visit).await;
    copy(c, "y, copied first").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(clip(a), "x, copied last");
}

/// Reading a copy whose formats Windows renders on demand moves the counter.
#[tokio::test]
async fn a_copy_rendered_on_demand_is_known_to_the_peer_afterwards() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    a.clipboard.offer_on_demand(vec![text("x")]);
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "x").await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Something only b can use, such as a folder.
    b.clipboard
        .offer(vec![Content::Files(vec![folder(&lan, 1)])]);
    let kept = b.clipboard.sequence();
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(clip(a), "x");
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        b.clipboard.sequence(),
        kept,
        "a copy b had before replaced its newer one"
    );
}

#[tokio::test]
async fn a_visit_that_ends_during_a_transfer_is_not_shown_as_sending() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    copy(&core, &"long ".repeat(20_000)).await;
    let link = session(&core, &peer.id).unwrap();
    let config =
        crate::flow::FlowConfig::new(FlowEdge::Right, FlowMode::Edge, 0, true, true).unwrap();
    let token = {
        let mut state = core.input.lock().unwrap();
        state.flow.peers.insert(peer.id.clone(), config);
        let token = state
            .flow
            .begin_switch(&peer.id, config.edge, Instant::now(), link)
            .unwrap();
        state.flow.switch.apply(SwitchEvent::Started {
            peer: peer.id.clone(),
            ok: true,
        });
        token
    };
    follow_clipboard(core.clone(), peer.id.clone(), Departure::Visit(token));
    assert!(matches!(remote.next().await, Some(Wire::FileStart { .. })));
    // The network goes away for good.
    drop(remote);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let copies = core.clipboard_follow.copies();
    assert_ne!(
        copies.get(&peer.id).map(|copy| copy.state),
        Some("sending"),
        "nothing is being sent any more"
    );
}

/// The return got lost with the connection. Control is here anyway, and what
/// the user copies here now is the newest copy.
#[tokio::test]
async fn a_copy_made_after_a_lost_connection_is_not_replaced() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "old").await;
    lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "old").await);
    copy(b, "y, from the visit").await;
    // The pointer crosses back, and the connection drops with the return in it.
    for (core, peer) in [(a, &lan.peers[1]), (b, &lan.peers[0])] {
        drop_session(core, &peer.id);
    }
    follow_clipboard(b.clone(), lan.peers[0].id.clone(), Departure::Return);
    tokio::time::sleep(Duration::from_millis(300)).await;
    copy(a, "z, copied at home later").await;
    lan.link(0, 1).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(clip(a), "z, copied at home later");
}

/// Long text is not small. Sending it again on every switch changes nothing:
/// the peer still has it, or it has something newer.
#[tokio::test]
async fn long_text_the_peer_has_is_not_streamed_on_every_switch() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let large = "x".repeat(4 * 1024 * 1024);
    copy(a, &large).await;
    for _ in 0..3 {
        let visit = lan.go(0, 1);
        let id = &lan.peers[1].id;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(within(Duration::from_secs(20), || clip(b) == large).await);
        assert!(
            within(Duration::from_secs(20), || !session(a, id)
                .unwrap()
                .clipboard
                .outgoing
                .load(Ordering::SeqCst))
            .await
        );
        lan.back(0, 1, visit).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(a.transfers.lock().unwrap().len(), 1);
}

/// Large files copied on B still travel to A when the user copies a word on A
/// and goes back to B. The word is newer than what is on its way.
#[tokio::test]
async fn an_older_copy_on_its_way_here_does_not_hold_back_a_newer_one() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let visit = lan.go(0, 1);
    copy(b, &"y".repeat(MAX_CLIPBOARD + 1)).await;
    // Stands for the seconds that a large copy needs.
    let transfer = test_hold::hold(&receive_folder(a).unwrap());
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    copy(a, "x, copied last").await;
    lan.go(0, 1);
    let arrived = within(Duration::from_secs(3), || clip(b) == "x, copied last").await;
    transfer.add_permits(100);
    assert!(arrived, "x waits for a copy that is no longer wanted");
}

/// A user who copies and switches at random. Whatever the timing, the copy
/// made last is on the computer the pointer is on, and it follows home.
async fn wander(seed: u64, computers: usize, long: bool) -> Option<String> {
    let lan = Lan::new(computers).await;
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut random = move |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) % below
    };
    let mut log = String::new();
    let mut at = 0;
    let mut visit = Uuid::nil();
    let mut expected = String::new();
    let start = Instant::now();
    for step in 0..14 {
        let pause = [0, 5, 20, 60, 150, 320][random(6) as usize];
        tokio::time::sleep(Duration::from_millis(pause)).await;
        let now = start.elapsed().as_millis();
        if random(5) < 2 {
            let size = if long && random(3) == 0 { 40_000 } else { 0 };
            expected = format!("{step}@{at}{}", " ".repeat(size));
            log += &format!("{now}: copy {step} on {at} ({size}); ");
            copy(&lan.cores[at], &expected).await;
        } else if at == 0 {
            at = 1 + random(computers as u64 - 1) as usize;
            log += &format!("{now}: to {at}; ");
            visit = lan.go(0, at);
        } else {
            log += &format!("{now}: home from {at}; ");
            lan.back(0, at, visit).await;
            at = 0;
        }
    }
    if expected.is_empty() {
        return None;
    }
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let mut seen = vec![(at, clip(&lan.cores[at]))];
    if at != 0 {
        lan.back(0, at, visit).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        seen.push((0, clip(&lan.cores[0])));
    }
    let wrong: Vec<_> = seen
        .iter()
        .filter(|(_, found)| *found != expected)
        .map(|(at, found)| format!("{at} has {:?}", found.trim_end()))
        .collect();
    (!wrong.is_empty()).then(|| {
        format!(
            "seed {seed}: {wrong:?}, expected {:?}. {log}",
            expected.trim_end()
        )
    })
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_copy_wins_however_the_pointer_wanders() {
    let mut walks = tokio::task::JoinSet::new();
    for seed in 0..16 {
        walks.spawn(wander(seed, 2, true));
        walks.spawn(wander(seed, 3, false));
    }
    while let Some(wrong) = walks.join_next().await {
        assert_eq!(wrong.unwrap(), None);
    }
}

/// A lost connection brings control home at once. What is copied there then is
/// newer than what the pointer copied just before.
#[tokio::test]
async fn a_copy_made_after_a_lost_connection_comes_along() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "old").await;
    lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "old").await);
    copy(b, "y, copied during the visit").await;
    lan.lose(0, 1).await;
    copy(a, "x").await;
    assert_eq!(lan.both_have(0, 1).await, ("x".into(), "x".into()));
}

/// The same when Flow between the two does not share the clipboard, so that
/// nothing follows the visit. Another computer can still bring the copy.
#[tokio::test]
async fn a_lost_visit_without_the_clipboard_counts_too() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let confirmed = SwitchEvent::Started {
        peer: lan.peers[1].id.clone(),
        ok: true,
    };
    lan.start(0, 1, false);
    assert!(a.input.lock().unwrap().flow.switch.apply(confirmed));
    copy(b, "y, copied during the visit").await;
    lan.lose(0, 1).await;
    copy(a, "x").await;
    assert_eq!(lan.both_have(0, 1).await, ("x".into(), "x".into()));
}

/// Y was copied on B, whose app is slow. Back home the pointer touches the
/// edge once more and is pulled back, and Y arrives. X is copied after that.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_copy_made_after_a_switch_that_was_called_off_comes_along() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "old").await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "old").await);
    lan.back(0, 1, visit).await;
    lan.brush(0, 1).await;
    copy(b, "y").await;
    assert!(within(Duration::from_secs(3), || clip(a) == "y").await);
    copy(a, "x").await;
    assert_eq!(lan.both_have(0, 1).await, ("x".into(), "x".into()));
}

/// The pointer brings Y home, where another app keeps the clipboard busy. It
/// touches the edge once more meanwhile. That visit copied nothing, but Y is
/// still due.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_switch_that_was_called_off_does_not_drop_the_copy_before_it() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "old").await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "old").await);
    copy(b, "y").await;
    a.clipboard.occupy(usize::MAX);
    lan.back(0, 1, visit).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    lan.brush(0, 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    a.clipboard.occupy(0);
    assert!(within(Duration::from_secs(3), || clip(a) == "y").await);
}

/// C has a copy that was made with the mouse of A. The mouse of C brings it to
/// B, but another app on C delays it until Y is copied on B.
#[tokio::test]
async fn a_delayed_copy_does_not_replace_one_made_during_the_visit() {
    let lan = Lan::new(3).await;
    let (a, b, c) = (&lan.cores[0], &lan.cores[1], &lan.cores[2]);
    copy(a, "x").await;
    let visit = lan.go(0, 2);
    assert!(within(Duration::from_secs(3), || clip(c) == "x").await);
    lan.back(0, 2, visit).await;
    c.clipboard_follow.long_after_the_guest();
    c.clipboard.occupy(usize::MAX);
    lan.go(2, 1);
    copy(b, "y").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    c.clipboard.occupy(0);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(clip(b), "y");
}

/// Y was copied on A with the mouse of B. Later the mouse of A brings Z home
/// from B.
#[tokio::test]
async fn a_copy_brought_home_replaces_what_a_guest_copied_before() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(b, "x").await;
    let visit = lan.go(1, 0);
    assert!(within(Duration::from_secs(3), || clip(a) == "x").await);
    copy(a, "y").await;
    lan.back(1, 0, visit).await;
    assert!(within(Duration::from_secs(3), || clip(b) == "y").await);
    a.clipboard_follow.long_after_the_guest();
    let visit = lan.go(0, 1);
    copy(b, "z").await;
    lan.back(0, 1, visit).await;
    assert!(within(Duration::from_secs(3), || clip(a) == "z").await);
}

/// Both computers have a mouse. The connection dropped while the pointer of A
/// was on B. Much later W is copied on B, and B's own pointer takes it to A.
#[tokio::test]
async fn a_copy_made_long_after_a_lost_visit_goes_with_the_own_pointer() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "old").await;
    lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "old").await);
    lan.lose(0, 1).await;
    copy(a, "x").await;
    b.clipboard_follow.long_after_the_guest();
    copy(b, "w").await;
    lan.go(1, 0);
    assert!(within(Duration::from_secs(3), || clip(a) == "w").await);
}

/// Flow from A to B does not share the clipboard, but from B to A it does.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_visit_without_the_clipboard_does_not_claim_later_copies() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(b, "old").await;
    let token = lan.start(0, 1, false);
    crate::flow::session_ended(&mut a.input.lock().unwrap().flow, &lan.peers[1].id);
    control_came_home(a);
    try_send(a, &lan.peers[1].id, FlowPacket::Stop.into_wire(Some(token)));
    lan.nobody_visits(1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    copy(a, "x").await;
    b.clipboard_follow.long_after_the_guest();
    copy(b, "w").await;
    lan.go(1, 0);
    assert!(within(Duration::from_secs(3), || clip(a) == "w").await);
}

/// The pointer of A left without a word, for example because A froze. B only
/// looks at its clipboard again much later.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_guest_is_gone_from_the_moment_it_left() {
    let lan = Lan::new(2).await;
    let b = &lan.cores[1];
    copy(b, "old").await;
    lan.start(0, 1, true);
    crate::input::stop_all(b);
    let left = Instant::now() - Duration::from_secs(11);
    b.input.lock().unwrap().hosted_until = Some(left);
    copy(b, "w").await;
    let counter = b.clipboard.sequence().unwrap();
    copy_here(b);
    let share = describe(b, &lan.peers[0].id, Departure::Return, counter);
    assert!(share.unwrap().found, "it counts as copied by the guest");
}

/// Something changes A's clipboard while the pointer is on B, like a password
/// manager that clears the password after a while. The copy from B is newer.
#[tokio::test]
async fn a_change_at_home_during_a_visit_is_older_than_the_copy_brought_home() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "secret").await;
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || clip(b) == "secret").await);
    // Nothing looks for late copies any more after a while.
    a.clipboard_follow.pass_on();
    tokio::time::sleep(Duration::from_millis(300)).await;
    copy(a, " ").await;
    copy(b, "y").await;
    lan.back(0, 1, visit).await;
    assert!(within(Duration::from_secs(3), || clip(a) == "y").await);
}

/// Files on `core`'s clipboard from other computers.
fn received_files(core: &Core) -> usize {
    let folder = std::fs::read_dir(receive_folder(core).unwrap());
    let names = folder.into_iter().flatten().flatten();
    names
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("Clipboard-")
        })
        .count()
}

/// A report went to B and was edited since. B takes no files any more, which
/// is said once and not over and over.
#[tokio::test]
async fn an_edited_file_that_is_refused_is_not_offered_without_end() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let report = lan.directories[0].path().join("report.txt");
    std::fs::write(&report, b"first").unwrap();
    a.clipboard
        .offer(vec![Content::Files(vec![report.clone()])]);
    let visit = lan.go(0, 1);
    assert!(within(Duration::from_secs(3), || received_files(b) > 0).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    lan.back(0, 1, visit).await;
    std::fs::write(&report, b"edited since").unwrap();
    b.data.lock().unwrap().peers[0].peer.permissions.files = false;
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = a.clipboard.reads();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(a.clipboard.reads(), before, "it is offered again");
}

/// The copied file is a log that its program goes on writing to.
#[tokio::test]
async fn a_copied_file_that_keeps_growing_is_sent_once_per_switch() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let path = lan.directories[0].path().join("log.txt");
    std::fs::write(&path, b"first").unwrap();
    a.clipboard.offer(vec![Content::Files(vec![path.clone()])]);
    let writer = tokio::spawn(async move {
        loop {
            use std::io::Write;
            let log = std::fs::OpenOptions::new().append(true).open(&path);
            writeln!(log.unwrap(), "more").unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let visit = lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    lan.back(0, 1, visit).await;
    let first = received_files(b);
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    writer.abort();
    assert_eq!((first, received_files(b)), (1, 2));
}

/// The delivery of Y takes long. In the meantime somebody who uses B itself
/// copies W there, which neither ends the delivery nor goes along.
#[tokio::test]
async fn someone_elses_copy_does_not_replace_the_one_on_its_way() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
    let guest = Stay::of_another(1);
    control_arrived(&core, &peer.id, None, Some(guest));
    copy(&core, "y").await;
    // 9.8 of the 10 seconds for late copies are gone.
    let left = Instant::now() - Duration::from_millis(9_800);
    let epoch = core.clipboard_follow.pass_on().unwrap();
    tokio::spawn({
        let (core, id) = (core.clone(), peer.id.clone());
        async move { follow(&core, &id, Departure::Return, epoch, left).await }
    });
    let Some(Wire::Clipboard { request, share, .. }) = remote.next().await else {
        panic!("expected the clipboard text");
    };
    core.clipboard_follow.long_after_the_guest();
    copy(&core, "w, private").await;
    assert!(!replaced(&core, &peer.id, share.unwrap()));
    // What B had before still makes way for the copy that the pointer made.
    let had_before = Stay::of_another(1).copy(1).unwrap();
    assert!(replaced(&core, &peer.id, had_before));
    tokio::time::sleep(Duration::from_millis(400)).await;
    remote
        .send(Wire::Ack {
            request,
            error: None,
        })
        .await;
    let next = tokio::time::timeout(Duration::from_millis(500), remote.next()).await;
    assert!(next.is_err(), "the private copy went along");
}

/// The write of Y1 is done, but its task has not run since. The write of Y2
/// waited for that one and comes next.
#[tokio::test]
async fn two_copies_that_land_together_keep_their_order() {
    let lan = Lan::new(3).await;
    let (a, b, c) = (&lan.cores[0], &lan.peers[1].id, &lan.peers[2].id);
    copy(a, "old").await;
    let pointer = Uuid::new_v4();
    let arriving = Arriving {
        share: Stay::by(pointer, 2).copy(1),
        started: copy_here(a),
    };
    let writing = a.clipboard_follow.write().await;
    copy(a, "y1").await;
    let counter = a.clipboard.sequence();
    let (result, ()) = tokio::join!(
        write_copy(a, c, ClipboardFormat::Text, text("y2"), arriving),
        async {
            let first = Stay::by(pointer, 1).copy(1);
            a.clipboard_follow.took(b, first, counter);
            drop(writing);
        }
    );
    assert_eq!((result.err(), clip(a)), (None, "y2".into()));
}

/// B runs an older version and is slow to take X1. The user returns, copies
/// X2 and goes back to B. X2 is not a late copy: it was there at the switch.
#[tokio::test]
async fn an_older_peer_gets_the_copy_made_before_the_switch() {
    let lan = Lan::speaking(crate::link::PNG_CLIPBOARD, 2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    copy(a, "x1").await;
    // Stands for the seconds that a picture or files need.
    let transfer = test_hold::hold(&receive_folder(b).unwrap());
    let visit = lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    lan.back(0, 1, visit).await;
    copy(a, "x2").await;
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    transfer.add_permits(100);
    assert!(within(Duration::from_secs(3), || clip(b) == "x2").await);
}

/// Older versions everywhere. A copy from C hangs on its way to A, so A waits
/// with X. In the meantime Z is copied on B, long after the switch.
#[tokio::test]
async fn an_older_peer_keeps_its_newer_copy_while_another_one_arrives() {
    let lan = Lan::speaking(crate::link::PNG_CLIPBOARD, 3).await;
    let (a, b, c) = (&lan.cores[0], &lan.cores[1], &lan.cores[2]);
    copy(a, "x").await;
    let visit = lan.go(0, 2);
    assert!(within(Duration::from_secs(3), || clip(c) == "x").await);
    copy(c, "y").await;
    let _transfer = test_hold::hold(&receive_folder(a).unwrap());
    lan.back(0, 2, visit).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    copy(b, "z").await;
    // C is gone, so there is nothing to wait for any more.
    drop_session(a, &lan.peers[2].id);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(clip(b), "z");
}

/// The computer with the mouse runs an older version, which does not number
/// its stays. The user copies Y here and chooses Return control.
#[tokio::test]
async fn return_control_brings_the_copy_to_an_older_version() {
    let (_directory, core, peer) = receiving_fixture();
    allow_clipboard(&core);
    let mut remote = connected_session(&core, &peer, crate::link::CAPS_LOCK_SYNC).await;
    let released = || {
        let owed = Ended::Receiving {
            owes_clipboard: true,
        };
        control_released(&core, &peer.id, Some(owed));
    };
    copy(&core, "from before").await;
    control_arrived(&core, &peer.id, Some(Uuid::new_v4()), None);
    released();
    let sent = tokio::time::timeout(Duration::from_millis(300), remote.next()).await;
    assert!(sent.is_err(), "nothing was copied during that visit");
    control_arrived(&core, &peer.id, Some(Uuid::new_v4()), None);
    copy(&core, "y").await;
    released();
    assert_eq!(remote.take_text().await, "y");
}

/// The user goes back and forth without copying again. The second time the
/// long text is still on the other computer, and nothing went wrong there.
#[tokio::test]
async fn long_text_that_is_already_there_is_not_shown_as_failed() {
    let lan = Lan::new(2).await;
    let (a, b) = (&lan.cores[0], &lan.cores[1]);
    let large = "x".repeat(MAX_CLIPBOARD + 1);
    copy(a, &large).await;
    lan.both_have(0, 1).await;
    assert_eq!(clip(b), large);
    lan.go(0, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let shown = b.clipboard_follow.copies().remove(&lan.peers[0].id);
    assert_eq!(shown.unwrap().state, "delivered");
}
